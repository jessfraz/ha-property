//! One typed contract for the native service, HA bridge and command-line client.
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use anyhow::Context as _;
use chrono::{NaiveDate, Utc};
use dropshot::{
    ApiDescription, Body, ClientErrorStatusCode as Status, ConfigDropshot, HttpError,
    HttpResponseAccepted, HttpResponseHeaders, HttpResponseOk, HttpServer, HttpServerStarter, Path,
    Query, RequestContext, TypedBody, endpoint,
};
use http::Response;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    county::{
        CountyError,
        los_angeles::assessment::{self, AddressCandidates},
        los_angeles::balance::{self, BrowserBalancePage},
        los_angeles::mail_notice::{self, MailReview, MailReviewRequest},
    },
    store::{ApplyRequest, ApplyResult, ObservationKind, Preview, PropertyState, Store},
    sync::{SyncRun, SyncStore},
    tax::{
        ledger::{Coverage, ImportInput, Observation, TaxError},
        reconcile::{BillView, InstallmentView, Reconciliation, reconcile},
    },
};

#[derive(Clone)]
pub struct Context {
    pub store: Store,
    pub syncs: SyncStore,
    owner: [u8; 32],
    integration: Option<[u8; 32]>,
    ingress_peer: Option<IpAddr>,
}
impl Context {
    pub fn new(store: Store, syncs: SyncStore, owner: &str) -> Self {
        Self {
            store,
            syncs,
            owner: Sha256::digest(owner).into(),
            integration: None,
            ingress_peer: None,
        }
    }
    pub fn with_integration(mut self, token: &str) -> Self {
        self.integration = Some(Sha256::digest(token).into());
        self
    }
    pub fn for_ingress(mut self, peer: IpAddr) -> Self {
        self.ingress_peer = Some(peer);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Health {
    pub status: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct System {
    pub service: String,
    pub version: String,
    pub api_version: u32,
    pub schema_version: u32,
    pub role: String,
}
pub type PropertyView = PropertyState;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum ResolveProperty {
    Address { address: String },
    Parcel { parcel: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PropertyUpdate {
    #[serde(deserialize_with = "required_bought_on")]
    #[schemars(required, schema_with = "nullable_bought_on_schema")]
    pub bought_on: Option<NaiveDate>,
}
fn required_bought_on<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NaiveDate>, D::Error> {
    Option::<NaiveDate>::deserialize(deserializer)
}
fn nullable_bought_on_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    // `required` enforces presence; an explicit null still clears the setting.
    <Option<NaiveDate> as JsonSchema>::json_schema(generator)
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_page: Option<String>,
}
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageQuery {
    pub limit: Option<usize>,
    pub page_token: Option<String>,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ApiError {
    pub error_code: String,
    pub message: String,
}
#[derive(Deserialize, JsonSchema)]
struct BillPath {
    id: String,
}
#[derive(Deserialize, JsonSchema)]
struct SyncPath {
    id: uuid::Uuid,
}
#[derive(Serialize, JsonSchema)]
struct PrivateHeaders {
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(rename = "cache-control")]
    cache_control: String,
}
type Private<T> = HttpResponseHeaders<HttpResponseOk<T>, PrivateHeaders>;
fn private<T: Serialize + JsonSchema + Send + Sync + 'static>(
    value: T,
    revision: Option<i64>,
) -> Private<T> {
    HttpResponseHeaders::new(
        HttpResponseOk(value),
        PrivateHeaders {
            etag: revision.map(|v| format!("\"{v}\"")),
            cache_control: "no-store".into(),
        },
    )
}
fn fail(status: Status, code: &'static str, message: &'static str) -> HttpError {
    HttpError::for_client_error(Some(code.into()), status, message.into())
}
impl From<TaxError> for HttpError {
    fn from(error: TaxError) -> Self {
        match error {
            TaxError::Invalid(message) => HttpError::for_client_error(
                Some("invalid_input".into()),
                Status::BAD_REQUEST,
                message.into(),
            ),
            TaxError::BindingMismatch => fail(
                Status::CONFLICT,
                "binding_mismatch",
                "Evidence belongs to another county or parcel.",
            ),
            TaxError::PropertyChanged => fail(
                Status::CONFLICT,
                "property_changed",
                "The confirmed property cannot be replaced by an import.",
            ),
            TaxError::ObservationConflict => fail(
                Status::CONFLICT,
                "observation_conflict",
                "An immutable observation changed.",
            ),
            TaxError::RevisionConflict => fail(
                Status::CONFLICT,
                "revision_conflict",
                "The ledger changed. Create a new preview.",
            ),
            TaxError::PreviewMismatch => fail(
                Status::CONFLICT,
                "preview_mismatch",
                "The import does not match its preview.",
            ),
            TaxError::IdempotencyConflict => fail(
                Status::CONFLICT,
                "idempotency_conflict",
                "The idempotency key belongs to another request.",
            ),
            TaxError::Capacity => fail(
                Status::PAYLOAD_TOO_LARGE,
                "capacity",
                "The ledger or import limit was reached.",
            ),
            _ => HttpError::for_unavail(
                Some("database_unavailable".into()),
                "The ledger is unavailable.".into(),
            ),
        }
    }
}
fn header<'a>(request: &'a RequestContext<Arc<Context>>, key: &str) -> Option<&'a str> {
    request
        .request
        .headers()
        .get(key)
        .and_then(|v| v.to_str().ok())
}
fn ingress_access(request: &RequestContext<Arc<Context>>) -> Result<(), HttpError> {
    if request
        .context()
        .ingress_peer
        .is_some_and(|expected| request.request.remote_addr().ip() != expected)
    {
        return Err(fail(
            Status::FORBIDDEN,
            "ingress_peer_required",
            "Only the Supervisor ingress peer is accepted.",
        ));
    }
    Ok(())
}
fn authenticate(
    request: &RequestContext<Arc<Context>>,
    write: bool,
) -> Result<&'static str, HttpError> {
    let context = request.context();
    if context.ingress_peer.is_some() {
        ingress_access(request)?;
        // Supervisor enforces panel_admin. Native requests cannot opt into this
        // path with forwarding headers. Custom request headers block ambient
        // cross-site form submissions on the peer-authenticated listener.
        if header(request, "x-remote-user-id").is_none_or(str::is_empty) {
            return Err(fail(
                Status::UNAUTHORIZED,
                "ha_user_required",
                "Home Assistant authentication is required.",
            ));
        }
        if write && header(request, "x-property-request") != Some("1") {
            return Err(fail(
                Status::FORBIDDEN,
                "browser_request_header_required",
                "Use the Property interface for imports and sync.",
            ));
        }
        return Ok("admin");
    }
    let token = header(request, "authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| v.len() <= 256)
        .ok_or_else(|| {
            fail(
                Status::UNAUTHORIZED,
                "unauthorized",
                "A bearer credential is required.",
            )
        })?;
    let digest: [u8; 32] = Sha256::digest(token).into();
    if bool::from(digest.ct_eq(&context.owner)) {
        return Ok("admin");
    }
    if context
        .integration
        .as_ref()
        .is_some_and(|v| bool::from(digest.ct_eq(v)))
    {
        if write && header(request, "x-property-admin") != Some("true") {
            return Err(fail(
                Status::FORBIDDEN,
                "admin_required",
                "An administrator is required.",
            ));
        }
        return Ok("integration");
    }
    Err(fail(
        Status::UNAUTHORIZED,
        "unauthorized",
        "The bearer credential is invalid.",
    ))
}
fn asset(content: String, mime: &'static str) -> Result<Response<Body>, HttpError> {
    asset_with_cache(content, mime, "no-store")
}

fn app_asset(
    request: &RequestContext<Arc<Context>>,
    content: &'static str,
    mime: &'static str,
) -> Result<Response<Body>, HttpError> {
    ingress_access(request)?;
    asset_with_cache(
        content,
        mime,
        ha_app_ui::cache_control_for(env!("HA_APP_ASSET_ID"), request.request.uri().query()),
    )
}

fn asset_with_cache(
    content: impl Into<Body>,
    mime: &'static str,
    cache_control: &'static str,
) -> Result<Response<Body>, HttpError> {
    Response::builder().header("content-type", mime).header("cache-control", cache_control)
        .header("x-content-type-options", "nosniff").header("referrer-policy", "no-referrer")
        .header("content-security-policy", "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-src blob:; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'self'")
        .body(content.into()).map_err(|_| HttpError::for_internal_error("response unavailable".into()))
}
/// Open the property ledger dashboard.
#[endpoint {method=GET,path="/",tags=["web"]}]
async fn index(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    let base = if request.context().ingress_peer.is_some() {
        header(&request, "x-ingress-path").unwrap_or("")
    } else {
        ""
    };
    if !base.is_empty()
        && (!base.starts_with('/')
            || base.starts_with("//")
            || base.len() > 2048
            || !base
                .bytes()
                .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'/' | b'_' | b'-')))
    {
        return Err(fail(
            Status::BAD_REQUEST,
            "invalid_ingress_path",
            "Invalid ingress prefix.",
        ));
    }
    asset(
        ha_app_ui::web_asset!("index.html").replace(
            "__PROPERTY_BASE__",
            &format!("{}/", base.trim_end_matches('/')),
        ),
        "text/html; charset=utf-8",
    )
}
#[endpoint {method=GET,path="/app.js",tags=["web"]}]
async fn app_js(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    app_asset(
        &request,
        ha_app_ui::web_asset!("app.js"),
        "text/javascript; charset=utf-8",
    )
}
#[endpoint {method=GET,path="/style.css",tags=["web"]}]
async fn app_css(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    app_asset(
        &request,
        ha_app_ui::web_asset!("style.css"),
        "text/css; charset=utf-8",
    )
}
#[endpoint {method=GET,path="/kit.js",tags=["web"]}]
async fn kit_js(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    asset_with_cache(
        ha_app_ui::SCRIPT,
        "text/javascript; charset=utf-8",
        ha_app_ui::asset_cache_control(request.request.uri().query()),
    )
}
#[endpoint {method=GET,path="/kit.css",tags=["web"]}]
async fn kit_css(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    asset_with_cache(
        ha_app_ui::STYLESHEET,
        "text/css; charset=utf-8",
        ha_app_ui::asset_cache_control(request.request.uri().query()),
    )
}
/// Check database readiness without exposing tax evidence or credentials.
#[endpoint {method=GET,path="/health",tags=["system"]}]
async fn health(request: RequestContext<Arc<Context>>) -> Result<Private<Health>, HttpError> {
    ingress_access(&request)?;
    request.context().store.health().await?;
    Ok(private(
        Health {
            status: "ok".into(),
        },
        None,
    ))
}
/// Read the service version, schema version and authenticated credential role.
#[endpoint {method=GET,path="/v1/system",tags=["system"]}]
async fn system(request: RequestContext<Arc<Context>>) -> Result<Private<System>, HttpError> {
    let role = authenticate(&request, false)?;
    Ok(private(
        System {
            service: "property".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            api_version: 1,
            schema_version: 1,
            role: role.into(),
        },
        None,
    ))
}
/// Read the confirmed county/parcel binding and collection coverage.
#[endpoint {method=GET,path="/v1/property",tags=["property"]}]
async fn property(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<PropertyView>, HttpError> {
    authenticate(&request, false)?;
    let mut state = request.context().store.property_state().await?;
    v1_coverage(&mut state.coverage);
    let revision = state.revision;
    Ok(private(state, Some(revision)))
}

/// Change only the optional history boundary; retain the confirmed parcel and evidence.
#[endpoint {method=PATCH,path="/v1/property",tags=["property"],request_body_max_bytes=1024}]
async fn update_property(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<PropertyUpdate>,
) -> Result<Private<PropertyView>, HttpError> {
    authenticate(&request, true)?;
    let revision = header(&request, "if-match")
        .and_then(|v| v.strip_prefix('"'))
        .and_then(|v| v.strip_suffix('"'))
        .and_then(|v| {
            v.parse::<i64>()
                .ok()
                .filter(|revision| revision.to_string() == v)
        })
        .filter(|v| *v >= 0)
        .ok_or_else(|| {
            fail(
                Status::PRECONDITION_REQUIRED,
                "if_match_required",
                "Supply the current property ETag in If-Match.",
            )
        })?;
    let mut state = request
        .context()
        .store
        .update_bought_on(body.into_inner().bought_on, revision, Utc::now())
        .await?;
    v1_coverage(&mut state.coverage);
    let revision = state.revision;
    Ok(private(state, Some(revision)))
}

/// Resolve a bounded LA County address candidate set without selecting or saving a parcel.
#[endpoint {method=POST,path="/v1/property/resolve",tags=["property"],request_body_max_bytes=8192}]
async fn resolve_property(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<ResolveProperty>,
) -> Result<Private<AddressCandidates>, HttpError> {
    authenticate(&request, true)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|_| {
            HttpError::for_unavail(
                Some("county_unavailable".into()),
                "The county lookup is unavailable.".into(),
            )
        })?;
    let result = match body.into_inner() {
        ResolveProperty::Address { address } => {
            assessment::address_candidates(&client, &address, Utc::now()).await
        }
        ResolveProperty::Parcel { parcel } => {
            assessment::parcel_candidates(&client, &parcel, Utc::now()).await
        }
    }
    .map_err(|error| match error {
        CountyError::InvalidEvidence(TaxError::Invalid(message)) => {
            fail(Status::BAD_REQUEST, "invalid_input", message)
        }
        _ => HttpError::for_unavail(
            Some("county_unavailable".into()),
            "The county lookup is unavailable. No property was saved.".into(),
        ),
    })?;
    Ok(private(result, None))
}
async fn projection(context: &Context) -> Result<Reconciliation, HttpError> {
    Ok(reconcile(
        &context.store.history_snapshot().await?,
        Utc::now(),
    ))
}

fn v1_coverage(coverage: &mut [Coverage]) {
    // Existing v1 clients reject unknown coverage fields. Project only detached
    // read responses, after reconciliation has used the stored metadata.
    // Import previews retain their exact input and preview hash.
    for source in coverage {
        source.reason = None;
        source.payment_history.clear();
    }
}

fn v1_sync(mut run: SyncRun) -> SyncRun {
    v1_coverage(&mut run.coverage);
    if let Some(page) = &mut run.page {
        v1_coverage(&mut page.coverage);
    }
    run
}
/// Reconcile notices, scoped balances and explicit payment allocations.
#[endpoint {method=GET,path="/v1/summary",tags=["tax"]}]
async fn summary(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<Reconciliation>, HttpError> {
    authenticate(&request, false)?;
    let mut value = projection(request.context()).await?;
    v1_coverage(&mut value.coverage);
    let revision = value.revision;
    Ok(private(value, Some(revision)))
}
fn page_limit(limit: Option<usize>) -> Result<usize, HttpError> {
    match limit.unwrap_or(50) {
        value @ 1..=200 => Ok(value),
        _ => Err(fail(
            Status::BAD_REQUEST,
            "invalid_input",
            "limit must be 1..200.",
        )),
    }
}
fn page_cursor(token: Option<&str>) -> Result<Option<(i64, String)>, HttpError> {
    let Some(token) = token else { return Ok(None) };
    if token.len() > 820 {
        return Err(fail(
            Status::BAD_REQUEST,
            "invalid_input",
            "Invalid page token.",
        ));
    }
    let (revision, key) = token
        .split_once(':')
        .ok_or_else(|| fail(Status::BAD_REQUEST, "invalid_input", "Invalid page token."))?;
    let revision = revision
        .parse::<i64>()
        .ok()
        .filter(|value| *value >= 0)
        .ok_or_else(|| fail(Status::BAD_REQUEST, "invalid_input", "Invalid page token."))?;
    let key = String::from_utf8(
        hex::decode(key)
            .map_err(|_| fail(Status::BAD_REQUEST, "invalid_input", "Invalid page token."))?,
    )
    .map_err(|_| fail(Status::BAD_REQUEST, "invalid_input", "Invalid page token."))?;
    Ok(Some((revision, key)))
}
fn paginate<T: Clone + Serialize>(
    mut values: Vec<T>,
    revision: i64,
    query: PageQuery,
    key: impl Fn(&T) -> String,
) -> Result<Page<T>, HttpError> {
    let limit = page_limit(query.limit)?;
    let cursor = page_cursor(query.page_token.as_deref())?;
    if cursor
        .as_ref()
        .is_some_and(|(expected, _)| *expected != revision)
    {
        return Err(fail(
            Status::CONFLICT,
            "revision_conflict",
            "The ledger changed. Restart pagination.",
        ));
    }
    let after = cursor.map(|(_, key)| key);
    values.sort_by_key(&key);
    let mut matching = values
        .into_iter()
        .filter(|v| after.as_ref().is_none_or(|after| key(v) > *after))
        .peekable();
    let mut items = Vec::new();
    let mut bytes = 0;
    // The HA bridge has an 8MiB response bound. Limit is a maximum count,
    // not a promise to exceed that transport's capacity for large evidence.
    // Keep 2MiB of headroom for the envelope, cursor and proxy bookkeeping.
    while items.len() < limit {
        let Some(value) = matching.peek() else { break };
        let length = serde_json::to_vec(value)
            .map_err(|_| HttpError::for_internal_error("page encoding failed".into()))?
            .len();
        if length > 6 * 1024 * 1024 {
            return Err(TaxError::Capacity.into());
        }
        if !items.is_empty() && bytes + length + items.len() > 6 * 1024 * 1024 {
            break;
        }
        if let Some(value) = matching.next() {
            bytes += length;
            items.push(value);
        }
    }
    let next_page = if matching.peek().is_some() {
        items
            .last()
            .map(|v| format!("{revision}:{}", hex::encode(key(v))))
    } else {
        None
    };
    Ok(Page { items, next_page })
}
/// List annual and supplemental bills, preserving source versions and missing notices.
#[endpoint {method=GET,path="/v1/tax/bills",tags=["tax"]}]
async fn bills(
    request: RequestContext<Arc<Context>>,
    query: Query<PageQuery>,
) -> Result<Private<Page<BillView>>, HttpError> {
    authenticate(&request, false)?;
    let value = projection(request.context()).await?;
    Ok(private(
        paginate(value.bills, value.revision, query.into_inner(), |v| {
            v.id.clone()
        })?,
        Some(value.revision),
    ))
}
/// Read a bill and its installment-specific evidence.
#[endpoint {method=GET,path="/v1/tax/bills/{id}",tags=["tax"]}]
async fn bill(
    request: RequestContext<Arc<Context>>,
    path: Path<BillPath>,
) -> Result<Private<BillView>, HttpError> {
    authenticate(&request, false)?;
    let value = projection(request.context()).await?;
    let id = path.into_inner().id;
    let bill = value
        .bills
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(|| fail(Status::NOT_FOUND, "not_found", "Bill not found."))?;
    Ok(private(bill, Some(value.revision)))
}
/// List installment deadlines, states and separately scoped county balances.
#[endpoint {method=GET,path="/v1/tax/installments",tags=["tax"]}]
async fn installments(
    request: RequestContext<Arc<Context>>,
    query: Query<PageQuery>,
) -> Result<Private<Page<InstallmentView>>, HttpError> {
    authenticate(&request, false)?;
    let value = projection(request.context()).await?;
    Ok(private(
        paginate(
            value.installments,
            value.revision,
            query.into_inner(),
            |v| v.id.clone(),
        )?,
        Some(value.revision),
    ))
}
async fn observations(
    context: &Context,
    query: PageQuery,
    kind: ObservationKind,
) -> Result<Private<Page<Observation>>, HttpError> {
    let limit = page_limit(query.limit)?;
    let cursor = page_cursor(query.page_token.as_deref())?;
    let rows = context
        .store
        .observation_page(
            kind,
            cursor.as_ref().map(|(_, key)| key.as_str()),
            u32::try_from(limit + 1)
                .map_err(|_| fail(Status::BAD_REQUEST, "invalid_input", "Invalid page limit."))?,
            cursor.as_ref().map(|(revision, _)| *revision),
        )
        .await?;
    Ok(private(
        paginate(rows.items, rows.revision, query, |value| value.id.clone())?,
        Some(rows.revision),
    ))
}
/// List assessment evidence without confusing assessed values with tax bills.
#[endpoint {method=GET,path="/v1/tax/assessments",tags=["tax"]}]
async fn assessments(
    request: RequestContext<Arc<Context>>,
    query: Query<PageQuery>,
) -> Result<Private<Page<Observation>>, HttpError> {
    authenticate(&request, false)?;
    observations(
        request.context(),
        query.into_inner(),
        ObservationKind::Assessment,
    )
    .await
}
/// List payment lifecycle evidence. This endpoint never submits a payment.
#[endpoint {method=GET,path="/v1/tax/payments",tags=["tax"]}]
async fn payments(
    request: RequestContext<Arc<Context>>,
    query: Query<PageQuery>,
) -> Result<Private<Page<Observation>>, HttpError> {
    authenticate(&request, false)?;
    observations(
        request.context(),
        query.into_inner(),
        ObservationKind::Payment,
    )
    .await
}
/// Validate a structured evidence import and preview its deterministic reconciliation.
#[endpoint {method=POST,path="/v1/imports/preview",tags=["imports"],request_body_max_bytes=4*1024*1024}]
async fn preview(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<ImportInput>,
) -> Result<Private<Preview>, HttpError> {
    authenticate(&request, true)?;
    let value = request.context().store.preview(body.into_inner()).await?;
    let revision = value.revision;
    Ok(private(value, Some(revision)))
}

/// Bind a visible county inquiry to the confirmed property before previewing it.
#[endpoint {method=POST,path="/v1/imports/county-balance-preview",tags=["imports"],request_body_max_bytes=4*1024*1024}]
async fn county_balance_preview(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<BrowserBalancePage>,
) -> Result<Private<Preview>, HttpError> {
    authenticate(&request, true)?;
    let context = request.context();
    let snapshot = context.store.history_snapshot().await?;
    let input = balance::import_page(&snapshot, &body.into_inner(), Utc::now())?;
    let value = context.store.preview(input).await?;
    let revision = value.revision;
    Ok(private(value, Some(revision)))
}
/// Match a Mail scan against the bound parcel and preview confirmed printed terms.
#[endpoint {method=POST,path="/v1/imports/mail-notice-review",tags=["imports"],request_body_max_bytes=2*1024*1024}]
async fn mail_notice_review(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<MailReviewRequest>,
) -> Result<Private<MailReview>, HttpError> {
    authenticate(&request, true)?;
    let snapshot = request.context().store.snapshot().await?;
    let review = mail_notice::review(&snapshot, body.into_inner(), Utc::now())?;
    Ok(private(review, Some(snapshot.revision)))
}
/// Apply the exact preview with optimistic revision and durable idempotency protection.
#[endpoint {method=POST,path="/v1/imports",tags=["imports"],request_body_max_bytes=8*1024*1024}]
async fn apply(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<ApplyRequest>,
) -> Result<Private<ApplyResult>, HttpError> {
    authenticate(&request, true)?;
    let input = body.into_inner();
    let expected = format!("\"{}\"", input.if_match);
    if header(&request, "if-match") != Some(expected.as_str()) {
        return Err(fail(
            Status::PRECONDITION_REQUIRED,
            "if_match_required",
            "Supply the preview revision in If-Match.",
        ));
    }
    let value = request.context().store.apply(input).await?;
    let revision = value.revision;
    Ok(private(value, Some(revision)))
}
/// Attempt deterministic county collection and retain explicit partial/unavailable coverage.
#[endpoint {method=POST,path="/v1/sync",tags=["sync"]}]
async fn sync_request(
    request: RequestContext<Arc<Context>>,
) -> Result<HttpResponseHeaders<HttpResponseAccepted<SyncRun>, PrivateHeaders>, HttpError> {
    authenticate(&request, true)?;
    let context = request.context();
    let snapshot = context.store.snapshot().await?;
    let binding = snapshot.property.ok_or_else(|| {
        fail(
            Status::CONFLICT,
            "property_required",
            "Confirm the county and parcel with an import first.",
        )
    })?;
    let run = context.syncs.request(&context.store, binding).await?;
    Ok(HttpResponseHeaders::new(
        HttpResponseAccepted(v1_sync(run)),
        PrivateHeaders {
            etag: None,
            cache_control: "no-store".into(),
        },
    ))
}
/// Read a durable county sync receipt, including failure and coverage details.
#[endpoint {method=GET,path="/v1/sync/{id}",tags=["sync"]}]
async fn sync_get(
    request: RequestContext<Arc<Context>>,
    path: Path<SyncPath>,
) -> Result<Private<SyncRun>, HttpError> {
    authenticate(&request, false)?;
    let mut run = request
        .context()
        .syncs
        .get(path.into_inner().id)
        .await?
        .ok_or_else(|| fail(Status::NOT_FOUND, "not_found", "Sync not found."))?;
    let state = request.context().store.property_state().await?;
    if let Some(binding) = &state.property
        && let Some(page) = &mut run.page
    {
        page.observations
            .retain(|value| binding.includes_observation(value));
    }
    Ok(private(v1_sync(run), None))
}
/// Read the schema generated from the running service's registered typed endpoints.
#[endpoint {method=GET,path="/openapi.json",tags=["system"]}]
async fn schema(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    let schema = openapi()
        .and_then(|v| serde_json::to_string_pretty(&v).map_err(Into::into))
        .map_err(|_| HttpError::for_internal_error("schema unavailable".into()))?;
    asset(schema, "application/json")
}
pub fn description() -> anyhow::Result<ApiDescription<Arc<Context>>> {
    let mut api = ApiDescription::new();
    let endpoints: [dropshot::ApiEndpoint<Arc<Context>>; 23] = [
        index.into(),
        app_js.into(),
        app_css.into(),
        kit_js.into(),
        kit_css.into(),
        health.into(),
        system.into(),
        property.into(),
        update_property.into(),
        resolve_property.into(),
        summary.into(),
        bills.into(),
        bill.into(),
        installments.into(),
        assessments.into(),
        payments.into(),
        preview.into(),
        county_balance_preview.into(),
        mail_notice_review.into(),
        apply.into(),
        sync_request.into(),
        sync_get.into(),
        schema.into(),
    ];
    for endpoint in endpoints {
        api.register(endpoint).context("register API endpoint")?;
    }
    Ok(api)
}
pub fn openapi() -> anyhow::Result<serde_json::Value> {
    description()?.openapi("Property API",semver::Version::parse(env!("CARGO_PKG_VERSION"))?)
        .description("Evidence-backed property tax ledger. Bearer authentication or trusted HA ingress. Imports require exact preview hash, If-Match revision and an idempotency key. No payment submission or mark-paid API.")
        .json().map_err(Into::into)
}
pub fn start(bind: SocketAddr, context: Arc<Context>) -> anyhow::Result<HttpServer<Arc<Context>>> {
    // Do not log URLs, request bodies, parcel IDs or provider responses.
    let logger = slog::Logger::root(slog::Discard, slog::o!());
    HttpServerStarter::new(
        &ConfigDropshot {
            bind_address: bind,
            default_request_body_max_bytes: 8 * 1024 * 1024,
            default_handler_task_mode: dropshot::HandlerTaskMode::Detached,
            ..Default::default()
        },
        description()?,
        context,
        &logger,
    )
    .map_err(|_| anyhow::anyhow!("start HTTP listener"))
    .map(HttpServerStarter::start)
}

#[cfg(test)]
mod tests {
    use crate::{
        api::v1_sync,
        county::CountySyncPage,
        sync::{SyncRun, SyncStatus},
        tax::ledger::{
            Coverage, CoverageReason, ImportInput, PaymentHistorySnapshot, PaymentHistorySource,
        },
    };

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct V1Coverage {
        capability: crate::tax::ledger::CoverageCapability,
        status: crate::tax::ledger::CoverageStatus,
        checked_at: chrono::DateTime<chrono::Utc>,
        detail: String,
    }
    #[derive(serde::Deserialize)]
    struct V1Page {
        coverage: Vec<V1Coverage>,
    }
    #[derive(serde::Deserialize)]
    struct V1Sync {
        coverage: Vec<V1Coverage>,
        page: Option<V1Page>,
    }

    #[test]
    fn sync_read_projection_preserves_both_legacy_coverage_shapes() {
        let input: ImportInput =
            serde_json::from_str(include_str!("../tests/fixtures/import.example.json")).unwrap();
        let coverage = input
            .coverage
            .into_iter()
            .map(|source| Coverage {
                reason: Some(CoverageReason::SourceLimit),
                payment_history: if source.capability
                    == crate::tax::ledger::CoverageCapability::Payments
                {
                    vec![PaymentHistorySnapshot {
                        source: PaymentHistorySource::LosAngeles,
                        binding: input.property.key.clone(),
                        fiscal_year: 2020,
                        effective_from: None,
                        published_on: "2020-11-07".parse().unwrap(),
                        collected_at: chrono::Utc::now(),
                        observation_ids: vec!["fictional-sync-row".into()],
                    }]
                } else {
                    Vec::new()
                },
                ..source
            })
            .collect::<Vec<_>>();
        let stored = SyncRun {
            id: uuid::Uuid::now_v7(),
            status: SyncStatus::Partial,
            started_at: chrono::Utc::now(),
            completed_at: Some(chrono::Utc::now()),
            error_code: None,
            coverage: coverage.clone(),
            page: Some(CountySyncPage {
                binding: input.property.key,
                observations: input.observations,
                coverage: coverage.clone(),
                next_cursor: None,
            }),
        };
        let response = serde_json::to_vec(&v1_sync(stored.clone())).unwrap();
        let legacy: V1Sync = serde_json::from_slice(&response).unwrap();
        let page = legacy.page.unwrap();
        for actual in [&legacy.coverage, &page.coverage] {
            assert_eq!(actual.len(), coverage.len());
            for (actual, expected) in actual.iter().zip(&coverage) {
                assert_eq!(actual.capability, expected.capability);
                assert_eq!(actual.status, expected.status);
                assert_eq!(actual.checked_at, expected.checked_at);
                assert_eq!(actual.detail, expected.detail);
            }
        }
        assert_eq!(stored.coverage, coverage);
        assert_eq!(stored.page.unwrap().coverage, coverage);
    }
}

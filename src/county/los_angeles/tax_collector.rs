//! Readers for the county's ordinary public web forms, not a supported API.
//!
//! Form actions and response shapes are checked on every request. A changed
//! dashboard is a coverage gap, never an empty ledger or a zero balance.
use std::{collections::BTreeMap, future::Future, time::Duration};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::America::Los_Angeles;
use reqwest::{Client, Response, Url};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    county::{CountyError, CountySyncRequest},
    tax::ledger::{
        Allocation, BillIdentity, CountyFips, Coverage, CoverageCapability, CoverageReason,
        CoverageStatus, Evidence, ImportInput, Observation, ObservationData, Payment,
        PaymentHistorySnapshot, PaymentHistorySource, PaymentStatus, SourceKind, TaxError,
    },
};

const BILL_VIEWER: &str = "https://ttc.lacounty.gov/request-duplicate-bill/";
const BILL_RESULT: &str = "https://ttc.lacounty.gov/secured-property-tax-results";
const HISTORY_VIEWER: &str = "https://ttc.lacounty.gov/property-tax-payment-history/";
const BALANCE_VIEWER: &str = "https://vcheck.ttc.lacounty.gov/";
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_PAGES: u32 = 20;

#[derive(Debug)]
pub struct TaxRead {
    pub observations: Vec<Observation>,
    pub coverage: Vec<Coverage>,
}

struct Sources {
    bill: Url,
    result: Url,
    history: Url,
    balance: Url,
}
impl Sources {
    fn official() -> Result<Self, CountyError> {
        Ok(Self {
            bill: parse_url(BILL_VIEWER)?,
            result: parse_url(BILL_RESULT)?,
            history: parse_url(HISTORY_VIEWER)?,
            balance: parse_url(BALANCE_VIEWER)?,
        })
    }
}
fn parse_url(value: &str) -> Result<Url, CountyError> {
    Url::parse(value).map_err(|_| CountyError::Unavailable)
}
fn invalid(message: &'static str) -> CountyError {
    CountyError::InvalidEvidence(TaxError::Invalid(message))
}
fn selector(value: &'static str) -> Result<Selector, CountyError> {
    Selector::parse(value).map_err(|_| invalid("county form selector is invalid"))
}
pub(super) fn ain(value: &str) -> Result<String, CountyError> {
    if value.len() > 20
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b' '))
    {
        return Err(invalid("Los Angeles parcel must be a ten-digit AIN"));
    }
    let digits: String = value
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(char::from)
        .collect();
    if digits.len() != 10 {
        return Err(invalid("Los Angeles parcel must be a ten-digit AIN"));
    }
    Ok(digits)
}
async fn body(mut response: Response) -> Result<String, CountyError> {
    if !response.status().is_success() {
        return Err(CountyError::Unavailable);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| CountyError::Unavailable)?
    {
        if chunk.len() > MAX_BODY.saturating_sub(bytes.len()) {
            return Err(invalid("county response exceeded the collection limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| invalid("county response was not UTF-8"))
}
fn coverage(
    capability: CoverageCapability,
    status: CoverageStatus,
    detail: impl Into<String>,
    at: DateTime<Utc>,
) -> Coverage {
    Coverage {
        reason: None,
        payment_history: Vec::new(),
        capability,
        status,
        detail: detail.into(),
        checked_at: at,
    }
}

/// The client is session-local, with cookie support and redirects disabled.
/// Only the current viewer's allowlisted lookup actions are submitted.
pub async fn collect(request: &CountySyncRequest, client: &Client) -> Result<TaxRead, CountyError> {
    // Finish each capability before the county adapter's overall deadline so
    // a stalled dashboard cannot discard another dashboard's completed read.
    collect_sources(
        request,
        client,
        &Sources::official()?,
        Duration::from_secs(45),
    )
    .await
}
async fn collect_sources(
    request: &CountySyncRequest,
    client: &Client,
    sources: &Sources,
    deadline: Duration,
) -> Result<TaxRead, CountyError> {
    if request.property.key.jurisdiction != CountyFips::los_angeles() {
        return Err(CountyError::BindingMismatch);
    }
    if request.cursor.is_some() {
        return Err(CountyError::InvalidCursor);
    }
    let requested_ain = ain(request.property.key.parcel.as_str())?;
    let (notice, history) = tokio::join!(
        before_deadline(
            deadline,
            read_notice(request, client, sources, &requested_ain)
        ),
        before_deadline(
            deadline,
            read_history(request, client, sources, &requested_ain)
        ),
    );
    let notices = match notice {
        Ok(value) => value,
        Err(CountyError::BindingMismatch) => coverage(
            CoverageCapability::Notices,
            CoverageStatus::Unavailable,
            "The bill viewer returned evidence for another parcel; no notice was imported.",
            request.requested_at,
        ),
        Err(_) => coverage(
            CoverageCapability::Notices,
            CoverageStatus::Unavailable,
            "The ordinary county bill lookup could not be verified. Existing notices are unchanged.",
            request.requested_at,
        ),
    };
    let (observations, payments) = match history {
        Ok(value) => value,
        Err(CountyError::BindingMismatch) => (
            Vec::new(),
            coverage(
                CoverageCapability::Payments,
                CoverageStatus::Unavailable,
                "The payment-history viewer returned another parcel; no payment evidence was imported.",
                request.requested_at,
            ),
        ),
        Err(_) => (
            Vec::new(),
            coverage(
                CoverageCapability::Payments,
                CoverageStatus::Unavailable,
                "The county payment-history lookup failed or changed shape. Existing history is unchanged.",
                request.requested_at,
            ),
        ),
    };
    let balances = read_balance(request, &sources.balance);
    let result = TaxRead {
        observations,
        coverage: vec![notices, payments, balances],
    };
    ImportInput {
        property: request.property.clone(),
        observations: result.observations.clone(),
        coverage: result.coverage.clone(),
    }
    .validate()?;
    Ok(result)
}

async fn before_deadline<T>(
    deadline: Duration,
    read: impl Future<Output = Result<T, CountyError>>,
) -> Result<T, CountyError> {
    tokio::time::timeout(deadline, read)
        .await
        .map_err(|_| CountyError::Unavailable)?
}

fn bill_form(html: &str, sources: &Sources) -> Result<Vec<(String, String)>, CountyError> {
    let document = Html::parse_document(html);
    let forms: Vec<_> = document.select(&selector("form#ainform")?).collect();
    if forms.len() != 1 {
        return Err(invalid("county bill lookup form changed"));
    }
    let form = forms[0];
    if form
        .value()
        .attr("method")
        .is_none_or(|value| !value.eq_ignore_ascii_case("post"))
    {
        return Err(invalid("county bill lookup method changed"));
    }
    let action = sources
        .bill
        .join(
            form.value()
                .attr("action")
                .ok_or_else(|| invalid("county bill form action is missing"))?,
        )
        .map_err(|_| invalid("county bill lookup action is invalid"))?;
    if action.origin() != sources.result.origin()
        || action.path().trim_end_matches('/') != sources.result.path().trim_end_matches('/')
        || action.query().is_some()
        || action.fragment().is_some()
    {
        return Err(invalid(
            "county bill lookup action is not the read-only viewer",
        ));
    }
    let inputs: Vec<_> = form.select(&selector("input[name=ain]")?).collect();
    if inputs.len() != 1 {
        return Err(invalid("county bill AIN control changed"));
    }
    let mut fields = Vec::new();
    for input in form.select(&selector("input[type=hidden]")?) {
        let name = input
            .value()
            .attr("name")
            .ok_or_else(|| invalid("county hidden form field has no name"))?;
        if !matches!(
            name,
            "timestamp" | "__VIEWSTATE" | "__EVENTVALIDATION" | "__VIEWSTATEGENERATOR" | "_wpnonce"
        ) {
            return Err(invalid(
                "county bill lookup has an unrecognized hidden control",
            ));
        }
        let value = input.value().attr("value").unwrap_or_default();
        if value.len() > 64 * 1024 {
            return Err(invalid("county form state exceeded its limit"));
        }
        if name != "timestamp" {
            fields.push((name.to_owned(), value.to_owned()));
        }
    }
    Ok(fields)
}
async fn read_notice(
    request: &CountySyncRequest,
    client: &Client,
    sources: &Sources,
    requested_ain: &str,
) -> Result<Coverage, CountyError> {
    let initial = body(
        client
            .get(sources.bill.clone())
            .send()
            .await
            .map_err(|_| CountyError::Unavailable)?,
    )
    .await?;
    let mut fields = bill_form(&initial, sources)?;
    fields.push(("ain".into(), requested_ain.into()));
    // This is the current viewer's ordinary submit handler: floor(Date.now()/1000).
    fields.push(("timestamp".into(), Utc::now().timestamp().to_string()));
    let response = body(
        client
            .post(sources.result.clone())
            .header("Origin", sources.bill.origin().ascii_serialization())
            .header("Referer", sources.bill.as_str())
            .form(&fields)
            .send()
            .await
            .map_err(|_| CountyError::Unavailable)?,
    )
    .await?;
    let document = Html::parse_document(&response);
    let no_record = document.select(&selector("h2, p")?).any(|item| {
        item.text()
            .collect::<String>()
            .trim()
            .to_ascii_lowercase()
            .starts_with("record not found")
    });
    if no_record {
        let mut result = coverage(
            CoverageCapability::Notices,
            CoverageStatus::Unavailable,
            "The ordinary bill viewer reported no record for this lookup. This is not proof that no notice exists; existing notices are unchanged.",
            request.requested_at,
        );
        result.reason = Some(CoverageReason::SourceLimit);
        return Ok(result);
    }
    // The verified current response has no bill for the configured parcel. A
    // future document response is not silently treated as parsed tax evidence.
    Err(invalid(
        "county bill viewer returned an unrecognized document response",
    ))
}
fn read_balance(request: &CountySyncRequest, source: &Url) -> Coverage {
    let mut result = coverage(
        CoverageCapability::Balances,
        CoverageStatus::Unavailable,
        format!(
            "Balances use the ordinary browser inquiry at {source}. Its published snapshot can be imported for the confirmed property. Complete verification only if the site presents a challenge; no balance is inferred from this server-side check."
        ),
        request.requested_at,
    );
    result.reason = Some(CoverageReason::BrowserCollectionRequired);
    result
}

#[derive(Deserialize)]
struct AjaxConfig {
    ajax_url: String,
    nonce: String,
}
fn ajax_config(html: &str, source: &Url) -> Result<AjaxConfig, CountyError> {
    let document = Html::parse_document(html);
    let mut found = None;
    for script in document.select(&selector("script")?) {
        let text = script.text().collect::<String>();
        let Some((_, tail)) = text.split_once("var phf_ajax") else {
            continue;
        };
        if found.is_some() {
            return Err(invalid("county payment form state is ambiguous"));
        }
        let (_, json) = tail
            .split_once('=')
            .ok_or_else(|| invalid("county payment form state changed"))?;
        let json = json.split_once(';').map_or(json, |(value, _)| value).trim();
        if json.len() > 16 * 1024 {
            return Err(invalid("county payment form state exceeded its limit"));
        }
        let config: AjaxConfig =
            serde_json::from_str(json).map_err(|_| invalid("county payment form state changed"))?;
        let endpoint = parse_url(&config.ajax_url)?;
        if endpoint.origin() != source.origin()
            || endpoint.path() != "/wp-admin/admin-ajax.php"
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || config.nonce.is_empty()
            || config.nonce.len() > 256
            || !config.nonce.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(invalid(
                "county payment lookup action is not the read-only viewer",
            ));
        }
        found = Some(config);
    }
    found.ok_or_else(|| invalid("county payment lookup form state is missing"))
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct HistoryRecord {
    payment_id: u64,
    ain: String,
    effective_date: String,
    installment_key: String,
    group_number: String,
    tax_paid: String,
    penalty_paid: String,
    cost_paid: String,
    total_paid: String,
    tax_year: u16,
    sequence: String,
    group_description: String,
}
#[derive(Deserialize, Serialize)]
struct HistoryEnvelope {
    success: bool,
    data: HistoryData,
}
#[derive(Deserialize, Serialize)]
struct HistoryData {
    status: u16,
    data: Option<Vec<HistoryRecord>>,
    meta: Option<HistoryMeta>,
}
#[derive(Deserialize, Serialize)]
struct HistoryMeta {
    #[serde(rename = "lastUpdated")]
    updated: String,
    #[serde(rename = "totalPages")]
    pages: u32,
    #[serde(rename = "totalRecords")]
    records: u32,
}
struct ParsedPage {
    records: Vec<HistoryRecord>,
    updated: NaiveDate,
    pages: u32,
    total: u32,
}
fn parse_page(bytes: &str, requested_ain: &str) -> Result<ParsedPage, CountyError> {
    let envelope: HistoryEnvelope = serde_json::from_str(bytes)
        .map_err(|_| invalid("county payment history response changed"))?;
    if !envelope.success || envelope.data.status != 200 {
        return Err(CountyError::Unavailable);
    }
    let meta = envelope
        .data
        .meta
        .ok_or_else(|| invalid("county payment history metadata is missing"))?;
    let records = envelope
        .data
        .data
        .ok_or_else(|| invalid("county payment history records are missing"))?;
    if records.is_empty()
        || meta.pages == 0
        || meta.pages > MAX_PAGES
        || meta.records == 0
        || meta.records > 1000
    {
        return Err(invalid(
            "county payment history coverage is missing or exceeds its limit",
        ));
    }
    for record in &records {
        if ain(&record.ain)? != requested_ain {
            return Err(CountyError::BindingMismatch);
        }
    }
    let updated = NaiveDate::parse_from_str(&meta.updated, "%Y-%m-%d")
        .map_err(|_| invalid("county history source date is invalid"))?;
    Ok(ParsedPage {
        records,
        updated,
        pages: meta.pages,
        total: meta.records,
    })
}
pub(super) fn cents(value: &str) -> Result<i64, CountyError> {
    let mut value = value.trim();
    let negative = value.starts_with('-');
    if negative {
        value = &value[1..];
    }
    if let Some(rest) = value.strip_prefix('$') {
        value = rest;
    }
    let (whole, fraction) = value
        .split_once('.')
        .ok_or_else(|| invalid("county money requires two decimal places"))?;
    if fraction.len() != 2 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid("county money has malformed cents"));
    }
    let groups: Vec<_> = whole.split(',').collect();
    if groups
        .iter()
        .any(|group| group.is_empty() || !group.bytes().all(|b| b.is_ascii_digit()))
        || (groups.len() > 1
            && (groups[0].len() > 3 || groups.iter().skip(1).any(|group| group.len() != 3)))
    {
        return Err(invalid("county money has malformed digit grouping"));
    }
    let whole = groups
        .concat()
        .parse::<i64>()
        .map_err(|_| invalid("county money is outside the supported range"))?;
    let fraction = fraction
        .parse::<i64>()
        .map_err(|_| invalid("county money is invalid"))?;
    let value = whole
        .checked_mul(100)
        .and_then(|v| v.checked_add(fraction))
        .ok_or_else(|| invalid("county money overflow"))?;
    if negative {
        value
            .checked_neg()
            .ok_or_else(|| invalid("county money overflow"))
    } else {
        Ok(value)
    }
}
fn local_midnight(date: NaiveDate) -> Result<DateTime<Utc>, CountyError> {
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| invalid("county date is invalid"))?;
    Los_Angeles
        .from_local_datetime(&midnight)
        .single()
        .map(|value| value.with_timezone(&Utc))
        .ok_or_else(|| invalid("county date is ambiguous"))
}
fn observation(
    record: &HistoryRecord,
    updated: NaiveDate,
    request: &CountySyncRequest,
) -> Result<Observation, CountyError> {
    if record.payment_id == 0
        || record.sequence.len() != 3
        || !record.sequence.bytes().all(|b| b.is_ascii_digit())
        || record.group_number.len() > 100
        || record.group_description.len() > 200
        || record.group_description.chars().any(char::is_control)
    {
        return Err(invalid(
            "county payment identity or classification is invalid",
        ));
    }
    let payment_date = NaiveDate::parse_from_str(&record.effective_date, "%m/%d/%Y")
        .map_err(|_| invalid("county payment date is invalid"))?;
    if payment_date > updated {
        return Err(invalid("county payment is newer than its source snapshot"));
    }
    let total = cents(&record.total_paid)?;
    let tax = cents(&record.tax_paid)?;
    let penalty = cents(&record.penalty_paid)?;
    let cost = cents(&record.cost_paid)?;
    if total == 0 || tax.checked_add(penalty).and_then(|v| v.checked_add(cost)) != Some(total) {
        return Err(invalid("county payment components do not match its total"));
    }
    let classification = record.group_description.to_ascii_uppercase();
    let words: Vec<_> = classification
        .split(|c: char| !c.is_ascii_alphanumeric())
        .collect();
    let refund = words
        .iter()
        .any(|word| matches!(*word, "REFUND" | "REFUNDED"));
    let returned = words
        .iter()
        .any(|word| matches!(*word, "RETURN" | "RETURNED" | "REVERSAL" | "REVERSED"));
    let status = match (refund, returned, total < 0) {
        (true, false, _) => PaymentStatus::Refunded,
        (false, true, _) => PaymentStatus::Reversed,
        (false, false, false) => PaymentStatus::CountyPosted,
        _ => {
            return Err(invalid(
                "county return classification is missing or ambiguous",
            ));
        }
    };
    let number = match record.installment_key.as_str() {
        "1" => Some(1),
        "2" => Some(2),
        _ => None,
    };
    let amount = total
        .checked_abs()
        .ok_or_else(|| invalid("county payment overflow"))?;
    let tax = tax
        .checked_abs()
        .ok_or_else(|| invalid("county payment overflow"))?;
    let allocations = if let Some(installment) = number.filter(|_| tax > 0) {
        vec![Allocation {
            bill: BillIdentity {
                jurisdiction: request.property.key.jurisdiction.clone(),
                parcel: request.property.key.parcel.clone(),
                fiscal_year: record.tax_year,
                sequence: record.sequence.clone(),
                source_version: "unversioned".into(),
            },
            installment,
            amount_cents: tax,
        }]
    } else {
        Vec::new()
    };
    let id = hex::encode(Sha256::digest(
        serde_json::to_vec(&(record, updated, &request.property.key))
            .map_err(|_| invalid("county payment could not be encoded"))?,
    ));
    // The county can reindex all numeric row IDs between publications. This
    // identifies one row in one snapshot, never a cross-publication receipt.
    let payment = Payment {
        reference: format!("la-history-v2:{id}"),
        status,
        amount_cents: amount,
        allocations,
    };
    Ok(Observation {
        id: format!("la-history-v2:{id}"),
        binding: request.property.key.clone(),
        evidence: Evidence {
            source: SourceKind::County,
            document: format!(
                "LA county payment history; source snapshot {updated}; {}",
                record.group_description
            ),
            url: Some(HISTORY_VIEWER.into()),
            observed_at: request.requested_at,
            effective_at: local_midnight(payment_date)?,
        },
        observation: ObservationData::Payment(payment),
    })
}
async fn read_history(
    request: &CountySyncRequest,
    client: &Client,
    sources: &Sources,
    requested_ain: &str,
) -> Result<(Vec<Observation>, Coverage), CountyError> {
    let initial = body(
        client
            .get(sources.history.clone())
            .send()
            .await
            .map_err(|_| CountyError::Unavailable)?,
    )
    .await?;
    let config = ajax_config(&initial, &sources.history)?;
    let mut records = BTreeMap::new();
    let mut expected = None;
    let mut page = 1;
    loop {
        let form = [
            ("action", "phf_fetch_data".to_owned()),
            ("ain", requested_ain.to_owned()),
            ("page", page.to_string()),
            ("nonce", config.nonce.clone()),
        ];
        let html = body(
            client
                .post(&config.ajax_url)
                .header("Referer", sources.history.as_str())
                .header("X-Requested-With", "XMLHttpRequest")
                .form(&form)
                .send()
                .await
                .map_err(|_| CountyError::Unavailable)?,
        )
        .await?;
        let parsed = parse_page(&html, requested_ain)?;
        let metadata = (parsed.updated, parsed.pages, parsed.total);
        if expected.is_some_and(|prior| prior != metadata) {
            return Err(invalid("county history changed during pagination"));
        }
        expected = Some(metadata);
        for record in parsed.records {
            if let Some(prior) = records.insert(record.payment_id, record.clone())
                && prior != record
            {
                return Err(invalid(
                    "county history has conflicting duplicate payment identifiers",
                ));
            }
        }
        if records.len() > 1000 {
            return Err(invalid("county payment history exceeded its limit"));
        }
        if page >= parsed.pages {
            break;
        }
        page += 1;
    }
    let (updated, _, total) = expected.ok_or_else(|| invalid("county history returned no page"))?;
    if usize::try_from(total).ok() != Some(records.len()) {
        return Err(invalid("county history page count did not reconcile"));
    }
    if updated
        > request
            .requested_at
            .with_timezone(&Los_Angeles)
            .date_naive()
    {
        return Err(invalid("county history source snapshot is in the future"));
    }
    let mut observations = Vec::new();
    let mut members: BTreeMap<u16, Vec<String>> = BTreeMap::new();
    for record in records.values() {
        let row = observation(record, updated, request)?;
        if request.property.includes_observation(&row) {
            members
                .entry(record.tax_year)
                .or_default()
                .push(row.id.clone());
            observations.push(row);
        }
    }
    let effective_from = request.property.history_start()?;
    let payment_history = members
        .into_iter()
        .map(|(fiscal_year, observation_ids)| PaymentHistorySnapshot {
            source: PaymentHistorySource::LosAngeles,
            binding: request.property.key.clone(),
            fiscal_year,
            effective_from,
            published_on: updated,
            collected_at: request.requested_at,
            observation_ids,
        })
        .collect();
    let stale = request
        .requested_at
        .with_timezone(&Los_Angeles)
        .date_naive()
        .signed_duration_since(updated)
        .num_days()
        > 7;
    let detail = format!(
        "County payment-history viewer, source snapshot {updated}; published three-fiscal-year window only. {} County-posted rows are not bank-submission receipts; fees are not credited as tax principal.",
        if stale {
            "The source snapshot is stale."
        } else {
            "Lifetime coverage is not established."
        }
    );
    let mut history_coverage = coverage(
        CoverageCapability::Payments,
        CoverageStatus::Partial,
        detail,
        request.requested_at,
    );
    history_coverage.payment_history = payment_history;
    Ok((observations, history_coverage))
}

#[cfg(test)]
mod tests {
    use crate::county::los_angeles::tax_collector::{
        HistoryEnvelope, Sources, cents, collect_sources, observation, parse_page,
    };
    use crate::{
        county::{CountyError, CountySyncRequest},
        tax::ledger::{
            BindingKey, CountyFips, CoverageCapability, CoverageReason, CoverageStatus, Evidence,
            ObservationData, ParcelId, PaymentStatus, PropertyBinding, SourceKind,
        },
    };
    use chrono::{TimeZone, Utc};
    use std::{
        collections::BTreeMap,
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::Duration,
    };

    #[derive(Clone, Copy)]
    enum Case {
        Snapshot(SnapshotCase),
        Normal,
        BillOutage,
        BillStall,
        WrongBinding,
        MalformedMoney,
        OverlappingPage,
        ChangedSnapshot,
        TooManyPages,
        UnsafeBillAction,
        UnknownInstallment,
        Returned,
        PositiveRefund,
        MixedReturn,
        FutureSnapshot,
        Fees,
        ConflictingDuplicate,
        NoHistory,
    }
    #[derive(Clone, Copy)]
    enum SnapshotCase {
        Original,
        NewerLegacy,
        OlderPublication,
        Reindexed,
        SamePublication,
        Corrected,
        DuplicateRows,
        RemovedRow,
        OutsideScope,
        Returned,
    }
    struct Site {
        sources: Sources,
        stop: Arc<AtomicBool>,
        requests: Arc<Mutex<Vec<String>>>,
        thread: Option<thread::JoinHandle<()>>,
    }
    impl Drop for Site {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
        }
    }
    impl Site {
        fn new(case: Case) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let sources = Sources {
                bill: format!("{origin}/request-duplicate-bill/").parse().unwrap(),
                result: format!("{origin}/secured-property-tax-results")
                    .parse()
                    .unwrap(),
                history: format!("{origin}/property-tax-payment-history/")
                    .parse()
                    .unwrap(),
                balance: format!("{origin}/balance").parse().unwrap(),
            };
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = requests.clone();
            let thread = thread::spawn(move || {
                let mut workers = Vec::new();
                while !stopped.load(Ordering::SeqCst) {
                    let (mut stream, _) = match listener.accept() {
                        Ok(value) => value,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(error) => panic!("{error}"),
                    };
                    let origin = origin.clone();
                    let seen = seen.clone();
                    let stopped = stopped.clone();
                    workers.push(thread::spawn(move || {
                    let Some((method, path, headers, body)) = read_request(&mut stream) else { return; };
                    let form: BTreeMap<String, String> =
                        url::form_urlencoded::parse(body.as_bytes())
                            .into_owned()
                            .collect();
                    seen.lock().unwrap().push(format!("{method} {path}"));
                    if matches!(case, Case::BillStall) && path == "/secured-property-tax-results" {
                        // Keep this socket open without blocking other dashboard reads.
                        while !stopped.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(2));
                        }
                        return;
                    }
                    let(status,content,cookie)=match path.as_str(){
                        "/request-duplicate-bill/"=>{
                            let action=if matches!(case,Case::UnsafeBillAction){"/request-duplicate-bill-mail/"}else{"/secured-property-tax-results"};
                            (200,format!("<form id='ainform' method='post' action='{action}' target='_blank'><input name='ain' type='number'><input type='hidden' name='timestamp'><input type='hidden' name='__VIEWSTATE' value='fictional-state'></form>"),true)
                        },
                        "/secured-property-tax-results"=>{
                            assert_eq!(method,"POST");assert_eq!(form.get("ain").map(String::as_str),Some("0000000001"));
                            assert_eq!(form.get("__VIEWSTATE").map(String::as_str),Some("fictional-state"));
                            assert!(form.get("timestamp").unwrap().parse::<i64>().unwrap()>1_000_000_000);
                            assert!(headers.get("cookie").is_some_and(|v|v.contains("lookup_session=fictional")));
                            assert!(headers.get("referer").unwrap().ends_with("/request-duplicate-bill/"));
                            if matches!(case,Case::BillOutage){(503,"unavailable".into(),false)}else{(200,"<h2>Record not found, make sure the AIN is valid!</h2>".into(),false)}
                        },
                        "/property-tax-payment-history/"=>(200,format!("<script id='phf-script-js-extra'>var phf_ajax = {{\"ajax_url\":\"{origin}/wp-admin/admin-ajax.php\",\"nonce\":\"fictional-nonce\"}};</script>"),true),
                        "/wp-admin/admin-ajax.php"=>{
                            assert_eq!(method,"POST");assert_eq!(form.get("action").map(String::as_str),Some("phf_fetch_data"));assert_eq!(form.get("ain").map(String::as_str),Some("0000000001"));
                            assert_eq!(form.get("nonce").map(String::as_str),Some("fictional-nonce"));assert!(headers.get("cookie").is_some_and(|v|v.contains("lookup_session=fictional")));
                            let page=form.get("page").unwrap();
                            let mut envelope:HistoryEnvelope=serde_json::from_str(if page=="1"{include_str!("../../../tests/fixtures/county/tax_history_page_1.json")}else{include_str!("../../../tests/fixtures/county/tax_history_page_2.json")}).unwrap();
                            let records=envelope.data.data.as_mut().unwrap();
                            match case{
                                Case::WrongBinding if page=="2"=>records[0].ain="0000000002".into(),
                                Case::MalformedMoney=>records[0].tax_paid="1,2X.00".into(),
                                Case::OverlappingPage if page=="2"=>{
                                    let first:HistoryEnvelope=serde_json::from_str(include_str!("../../../tests/fixtures/county/tax_history_page_1.json")).unwrap();records.insert(0,first.data.data.unwrap().remove(0));
                                },
                                Case::ChangedSnapshot if page=="2"=>envelope.data.meta.as_mut().unwrap().updated="2030-11-07".into(),
                                Case::TooManyPages=>envelope.data.meta.as_mut().unwrap().pages=21,
                                Case::FutureSnapshot=>envelope.data.meta.as_mut().unwrap().updated="2030-11-08".into(),
                                Case::ConflictingDuplicate if page=="2"=>records[0].payment_id=1001,
                                Case::NoHistory=>{envelope.data.status=404;envelope.data.data=None;envelope.data.meta=None;},
                                Case::PositiveRefund=>records[0].group_description="Fictional refund".into(),
                                Case::Fees=>{let record=&mut records[0];record.penalty_paid="60.00".into();record.cost_paid="10.00".into();record.total_paid=if page=="1"{"670.00"}else{"370.00"}.into();},
                                Case::MixedReturn if page=="2"=>{let record=&mut records[0];record.group_description="Fictional refund".into();record.sequence="000".into();record.effective_date="11/06/2030".into();record.tax_paid="-600.00".into();record.total_paid="-600.00".into();},
                                Case::UnknownInstallment=>records[0].installment_key="0".into(),
                                Case::Returned=>{let record=&mut records[0];record.group_description="Fictional returned check".into();record.tax_paid=format!("-{}",record.tax_paid);record.total_paid=format!("-{}",record.total_paid);},
                                _=>{},
                            }
                            if let Case::Snapshot(snapshot) = case {
                                let record = &mut envelope.data.data.as_mut().unwrap()[0];
                                record.effective_date = "11/05/2020".into();
                                record.tax_year = if matches!(snapshot, SnapshotCase::OutsideScope) { 2021 } else { 2020 };
                                let reindexed = !matches!(snapshot, SnapshotCase::Original | SnapshotCase::NewerLegacy);
                                if reindexed { record.payment_id += 500; }
                                if matches!(snapshot, SnapshotCase::Corrected | SnapshotCase::NewerLegacy) && page == "1" {
                                    record.tax_paid = "400.00".into();
                                    record.total_paid = "400.00".into();
                                }
                                if matches!(snapshot, SnapshotCase::DuplicateRows) && page == "2" {
                                    record.sequence = "000".into();
                                    record.tax_paid = "600.00".into();
                                    record.total_paid = "600.00".into();
                                }
                                if matches!(snapshot, SnapshotCase::Returned) && page == "2" {
                                    record.sequence = "000".into();
                                    record.effective_date = "11/06/2020".into();
                                    record.tax_paid = "-600.00".into();
                                    record.total_paid = "-600.00".into();
                                    record.group_description = "Fictional refund".into();
                                }
                                envelope.data.meta.as_mut().unwrap().updated = match snapshot {
                                    SnapshotCase::NewerLegacy => "2020-11-26",
                                    SnapshotCase::OlderPublication => "2020-11-25",
                                    SnapshotCase::Original | SnapshotCase::SamePublication => "2020-11-06",
                                    _ => "2020-11-07",
                                }.into();
                                if matches!(snapshot, SnapshotCase::RemovedRow) {
                                    let meta = envelope.data.meta.as_mut().unwrap();
                                    meta.pages = 1;
                                    meta.records = 1;
                                }
                            }
                            (200,serde_json::to_string(&envelope).unwrap(),false)
                        },
                        "/balance"=>(200,"<form id='termsForm' method='post' action='index.php?page=terms'><button class='g-recaptcha'>Submit</button></form>".into(),false),
                        _=>(500,"unexpected request".into(),false),
                    };
                    let cookie = if cookie {
                        "Set-Cookie: lookup_session=fictional; Path=/\r\n"
                    } else {
                        ""
                    };
                    write!(stream,"HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nContent-Type: text/html\r\n{cookie}Connection: close\r\n\r\n{content}",content.len()).unwrap();
                    }));
                }
                for worker in workers {
                    worker.join().unwrap();
                }
            });
            Self {
                sources,
                stop,
                requests,
                thread: Some(thread),
            }
        }
    }
    fn read_request(
        stream: &mut TcpStream,
    ) -> Option<(String, String, BTreeMap<String, String>, String)> {
        // On macOS, accepted sockets inherit the listener's nonblocking flag.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut bytes = Vec::new();
        let header_end;
        loop {
            let mut part = [0; 4096];
            let len = stream.read(&mut part).ok()?;
            if len == 0 {
                return None;
            }
            bytes.extend_from_slice(&part[..len]);
            if let Some(position) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
                header_end = position + 4;
                break;
            }
            assert!(bytes.len() < 65536);
        }
        let head = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let mut lines = head.split("\r\n");
        let request: Vec<_> = lines.next().unwrap().split_whitespace().collect();
        let method = request[0].to_owned();
        let path = request[1].to_owned();
        let headers: BTreeMap<String, String> = lines
            .filter_map(|v| v.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().into()))
            .collect();
        let length = headers
            .get("content-length")
            .map(|v| v.parse::<usize>().unwrap())
            .unwrap_or(0);
        while bytes.len() < header_end + length {
            let mut part = [0; 4096];
            let len = stream.read(&mut part).ok()?;
            if len == 0 {
                return None;
            }
            bytes.extend_from_slice(&part[..len]);
        }
        Some((
            method,
            path,
            headers,
            String::from_utf8(bytes[header_end..header_end + length].to_vec()).unwrap(),
        ))
    }
    fn request() -> CountySyncRequest {
        let at = Utc.with_ymd_and_hms(2030, 11, 7, 12, 0, 0).unwrap();
        let key = BindingKey {
            jurisdiction: CountyFips::los_angeles(),
            parcel: ParcelId::try_from("0000000001".to_owned()).unwrap(),
        };
        CountySyncRequest {
            property: PropertyBinding {
                bought_on: None,
                key,
                label: "Fictional property".into(),
                confirmed_at: at,
                confirmation: Evidence {
                    source: SourceKind::County,
                    document: "Fictional county parcel confirmation".into(),
                    url: None,
                    observed_at: at,
                    effective_at: at,
                },
            },
            cursor: None,
            requested_at: at,
        }
    }
    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .cookie_store(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }
    #[tokio::test]
    async fn normal_forms_cookies_and_pages_collect_postings_despite_other_source_gaps() {
        let site = Site::new(Case::Normal);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(read.observations.len(), 2);
        for value in &read.observations {
            let ObservationData::Payment(payment) = &value.observation else {
                panic!("expected payment")
            };
            assert_eq!(payment.status, PaymentStatus::CountyPosted);
            assert_eq!(payment.allocations.len(), 1);
            assert_eq!(payment.allocations[0].installment, 1);
            assert_eq!(payment.allocations[0].bill.source_version, "unversioned");
            assert_eq!(value.binding, request().property.key);
        }
        assert!(
            read.coverage
                .iter()
                .any(|v| v.capability == CoverageCapability::Payments
                    && v.status == CoverageStatus::Partial)
        );
        assert!(
            read.coverage
                .iter()
                .any(|v| v.capability == CoverageCapability::Notices
                    && v.status == CoverageStatus::Unavailable
                    && v.detail.contains("no record"))
        );
        assert!(
            read.coverage
                .iter()
                .any(|v| v.capability == CoverageCapability::Balances
                    && v.reason == Some(CoverageReason::BrowserCollectionRequired))
        );
        assert_eq!(site.requests.lock().unwrap().len(), 5);
    }
    #[tokio::test]
    async fn notice_outage_does_not_discard_working_payment_reads() {
        let site = Site::new(Case::BillOutage);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(read.observations.len(), 2);
    }
    #[tokio::test]
    async fn stalled_bill_read_cannot_discard_completed_payment_history() {
        let site = Site::new(Case::BillStall);
        let read = tokio::time::timeout(
            Duration::from_secs(3),
            collect_sources(&request(), &client(), &site.sources, Duration::from_secs(1)),
        )
        .await
        .expect("each capability must finish before the outer county deadline")
        .unwrap();
        assert_eq!(read.observations.len(), 2);
        assert!(
            read.coverage
                .iter()
                .any(|value| value.capability == CoverageCapability::Notices
                    && value.status == CoverageStatus::Unavailable)
        );
        assert!(
            read.coverage
                .iter()
                .any(|value| value.capability == CoverageCapability::Payments
                    && value.status == CoverageStatus::Partial)
        );
    }
    #[tokio::test]
    async fn mismatched_or_malformed_or_inconsistent_sources_are_not_empty_success() {
        for case in [
            Case::WrongBinding,
            Case::MalformedMoney,
            Case::ChangedSnapshot,
            Case::TooManyPages,
            Case::FutureSnapshot,
            Case::ConflictingDuplicate,
            Case::NoHistory,
        ] {
            let site = Site::new(case);
            let read =
                collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
                    .await
                    .unwrap();
            assert!(read.observations.is_empty());
            assert!(
                read.coverage
                    .iter()
                    .any(|v| v.capability == CoverageCapability::Payments
                        && v.status == CoverageStatus::Unavailable)
            );
        }
    }
    #[tokio::test]
    async fn identical_overlapping_rows_are_deduplicated_but_every_expected_record_is_retained() {
        let site = Site::new(Case::OverlappingPage);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(read.observations.len(), 2);
        assert_ne!(read.observations[0].id, read.observations[1].id);
    }
    #[tokio::test]
    async fn changed_form_cannot_submit_a_support_or_duplicate_notice_request() {
        let site = Site::new(Case::UnsafeBillAction);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(read.observations.len(), 2);
        assert!(
            !site
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|path| path == "POST /request-duplicate-bill-mail/"
                    || path == "POST /secured-property-tax-results")
        );
    }
    #[tokio::test]
    async fn unsupported_installment_never_guesses_an_allocation() {
        let site = Site::new(Case::UnknownInstallment);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(read.observations.iter().all(
            |v| matches!(&v.observation,ObservationData::Payment(p)if p.allocations.is_empty())
        ));
    }
    #[tokio::test]
    async fn explicit_return_retains_source_reference_and_does_not_create_posted_credit() {
        let site = Site::new(Case::Returned);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(read.observations.iter().all(|v|matches!(&v.observation,ObservationData::Payment(p)if p.status==PaymentStatus::Reversed&&p.amount_cents>0&&p.allocations[0].installment==1)));
    }
    #[test]
    fn decimal_money_never_rounds_or_fills_missing_values() {
        assert_eq!(cents("1,234.56").unwrap(), 123456);
        assert_eq!(cents("-0.25").unwrap(), -25);
        for value in [
            "",
            "1.234",
            "1,2.34",
            "NaN",
            "1e3",
            "1.2",
            "1.00oops",
            "92233720368547758.08",
        ] {
            assert!(cents(value).is_err());
        }
    }
    #[test]
    fn actual_typed_parser_rejects_foreign_binding_and_preserves_source_event_dates() {
        let raw = include_str!("../../../tests/fixtures/county/tax_history_page_1.json");
        assert!(matches!(
            parse_page(raw, "0000000002"),
            Err(CountyError::BindingMismatch)
        ));
        let page = parse_page(raw, "0000000001").unwrap();
        let value = observation(&page.records[0], page.updated, &request()).unwrap();
        assert_eq!(
            value.evidence.effective_at,
            Utc.with_ymd_and_hms(2030, 11, 5, 8, 0, 0).unwrap()
        );
        assert!(value.evidence.document.contains("2030-11-06"));
    }
    #[tokio::test]
    async fn explicit_positive_refund_is_never_a_county_posted_credit() {
        let site = Site::new(Case::PositiveRefund);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(read.observations.iter().all(|value| matches!(&value.observation, ObservationData::Payment(payment) if payment.status == PaymentStatus::Refunded)));
    }
    #[tokio::test]
    async fn penalty_and_cost_are_retained_in_total_but_not_credited_as_principal() {
        let site = Site::new(Case::Fees);
        let read = collect_sources(&request(), &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        let ObservationData::Payment(payment) = &read.observations[0].observation else {
            panic!("expected payment")
        };
        assert_eq!(payment.amount_cents, 67000);
        assert_eq!(payment.allocations[0].amount_cents, 60000);
    }
    #[tokio::test]
    async fn real_producer_does_not_leave_prior_credit_paid_after_differently_identified_refund() {
        use crate::tax::{
            ledger::{BillIdentity, BillKind, Installment, Notice, Observation, Snapshot},
            reconcile::{InstallmentState, reconcile},
        };
        let site = Site::new(Case::MixedReturn);
        let request = request();
        let read = collect_sources(&request, &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap();
        let references: Vec<_> = read
            .observations
            .iter()
            .filter_map(|value| match &value.observation {
                ObservationData::Payment(payment) => Some(payment.reference.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(references.len(), 2);
        assert_ne!(references[0], references[1]);
        let identity = BillIdentity {
            jurisdiction: request.property.key.jurisdiction.clone(),
            parcel: request.property.key.parcel.clone(),
            fiscal_year: 2030,
            sequence: "000".into(),
            source_version: "unversioned".into(),
        };
        let notice = Observation {
            id: "fictional-notice".into(),
            binding: request.property.key.clone(),
            evidence: request.property.confirmation.clone(),
            observation: ObservationData::Notice(Notice {
                identity,
                bill_kind: BillKind::Annual,
                supersedes: None,
                installments: vec![
                    Installment {
                        number: 1,
                        amount_cents: 60000,
                        due_date: chrono::NaiveDate::from_ymd_opt(2030, 11, 1).unwrap(),
                        delinquent_at: Utc.with_ymd_and_hms(2030, 12, 11, 1, 0, 0).unwrap(),
                        timezone: chrono_tz::America::Los_Angeles,
                    },
                    Installment {
                        number: 2,
                        amount_cents: 60000,
                        due_date: chrono::NaiveDate::from_ymd_opt(2031, 2, 1).unwrap(),
                        delinquent_at: Utc.with_ymd_and_hms(2031, 4, 11, 0, 0, 0).unwrap(),
                        timezone: chrono_tz::America::Los_Angeles,
                    },
                ],
            }),
        };
        let mut observations = vec![notice];
        observations.extend(read.observations);
        let snapshot = Snapshot {
            revision: 1,
            property: Some(request.property),
            observations,
            coverage: read.coverage,
        };
        let result = reconcile(&snapshot, request.requested_at);
        let first = result
            .installments
            .iter()
            .find(|value| value.number == 1)
            .unwrap();
        let second = result
            .installments
            .iter()
            .find(|value| value.number == 2)
            .unwrap();
        assert_ne!(first.state, InstallmentState::Paid);
        assert_eq!(second.state, InstallmentState::Open);
    }
    #[tokio::test]
    async fn wrong_jurisdiction_and_unknown_cursor_never_start_a_lookup() {
        let site = Site::new(Case::Normal);
        let mut request = request();
        request.property.key.jurisdiction = CountyFips::try_from("06001".to_owned()).unwrap();
        assert!(matches!(
            collect_sources(&request, &client(), &site.sources, Duration::from_secs(5)).await,
            Err(CountyError::BindingMismatch)
        ));
        request.property.key.jurisdiction = CountyFips::los_angeles();
        request.cursor = Some("fictional-unknown-cursor".into());
        assert!(matches!(
            collect_sources(&request, &client(), &site.sources, Duration::from_secs(5)).await,
            Err(CountyError::InvalidCursor)
        ));
        assert!(site.requests.lock().unwrap().is_empty());
    }

    async fn history_read(case: Case, at: chrono::DateTime<Utc>) -> super::TaxRead {
        let site = Site::new(case);
        let mut request = request();
        request.requested_at = at;
        collect_sources(&request, &client(), &site.sources, Duration::from_secs(5))
            .await
            .unwrap()
    }

    fn legacy_history(mut read: super::TaxRead) -> super::TaxRead {
        // This is the actual released import shape, intentionally lacking the
        // new optional metadata. Exercise migration without rewriting stored rows.
        #[derive(serde::Serialize)]
        struct LegacyCoverage {
            capability: CoverageCapability,
            status: CoverageStatus,
            checked_at: chrono::DateTime<Utc>,
            detail: String,
        }
        for (index, row) in read.observations.iter_mut().enumerate() {
            row.id = row.id.replace("la-history-v2:", "la-history:");
            let ObservationData::Payment(payment) = &mut row.observation else {
                panic!("payment expected")
            };
            payment.reference = format!("la-payment:{}", 1001 + index);
        }
        let legacy = read
            .coverage
            .into_iter()
            .map(|source| LegacyCoverage {
                capability: source.capability,
                status: source.status,
                checked_at: source.checked_at,
                detail: source.detail,
            })
            .collect::<Vec<_>>();
        read.coverage = serde_json::from_slice(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        read
    }

    fn history_notices(
        rows: &[crate::tax::ledger::Observation],
    ) -> Vec<crate::tax::ledger::Observation> {
        use crate::tax::ledger::{BillKind, Installment, Notice, Observation};
        rows.iter()
            .enumerate()
            .map(|(index, row)| {
                let ObservationData::Payment(payment) = &row.observation else {
                    panic!("payment expected")
                };
                let allocation = &payment.allocations[0];
                Observation {
                    id: format!("fictional-history-notice-{index}"),
                    binding: row.binding.clone(),
                    evidence: request().property.confirmation,
                    observation: ObservationData::Notice(Notice {
                        identity: allocation.bill.clone(),
                        bill_kind: BillKind::Annual,
                        supersedes: None,
                        installments: vec![Installment {
                            number: 1,
                            amount_cents: allocation.amount_cents,
                            due_date: "2030-11-01".parse().unwrap(),
                            delinquent_at: "2030-12-11T01:00:00Z".parse().unwrap(),
                            timezone: chrono_tz::America::Los_Angeles,
                        }],
                    }),
                }
            })
            .collect()
    }

    fn history_input(read: super::TaxRead) -> crate::tax::ledger::ImportInput {
        crate::tax::ledger::ImportInput {
            property: request().property,
            observations: read.observations,
            coverage: read.coverage,
        }
    }

    async fn history_import(origin: &str, mut input: crate::tax::ledger::ImportInput, key: &str) {
        use crate::store::{ApplyRequest, ApplyResult, Preview};
        use sha2::{Digest, Sha256};
        let client = reqwest::Client::new();
        let prior: crate::api::Page<crate::tax::ledger::Observation> = client
            .get(format!("{origin}/v1/tax/payments?limit=200"))
            .bearer_auth("fictional-history-owner-credential-32-characters")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        for row in &mut input.observations {
            if let Some(existing) = prior.items.iter().find(|existing| existing.id == row.id) {
                let mut comparison = row.clone();
                comparison.evidence.observed_at = existing.evidence.observed_at;
                if comparison == *existing {
                    *row = existing.clone();
                }
            }
        }
        let preview: Preview = client
            .post(format!("{origin}/v1/imports/preview"))
            .bearer_auth("fictional-history-owner-credential-32-characters")
            .json(&input)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(preview.input, input);
        assert_eq!(
            preview.hash,
            hex::encode(Sha256::digest(
                serde_json::to_vec(&(preview.revision, &input)).unwrap()
            ))
        );
        let revision = preview.revision;
        let result: ApplyResult = client
            .post(format!("{origin}/v1/imports"))
            .bearer_auth("fictional-history-owner-credential-32-characters")
            .header("if-match", format!("\"{revision}\""))
            .json(&ApplyRequest {
                preview,
                if_match: revision,
                idempotency_key: key.into(),
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result.revision, revision + 1);
    }

    async fn history_summary(origin: &str) -> crate::tax::reconcile::Reconciliation {
        reqwest::Client::new()
            .get(format!("{origin}/v1/summary"))
            .bearer_auth("fictional-history-owner-credential-32-characters")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn history_snapshots_reindex_without_double_credit_and_preserve_same_batch_multiplicity()
    {
        use crate::{
            api,
            store::Store,
            sync::SyncStore,
            tax::{ledger::ImportInput, reconcile::InstallmentState},
        };
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("ledger.sqlite3"))
            .await
            .unwrap();
        let syncs = SyncStore::open(dir.path().join("sync.sqlite3"))
            .await
            .unwrap();
        let server = api::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(api::Context::new(
                store.clone(),
                syncs.clone(),
                "fictional-history-owner-credential-32-characters",
            )),
        )
        .unwrap();
        let origin = format!("http://{}", server.local_addr());
        let at = Utc::now();
        let original =
            legacy_history(history_read(Case::Snapshot(SnapshotCase::Original), at).await);
        let mut observations = history_notices(&original.observations);
        let originals = original.observations.clone();
        observations.extend(original.observations);
        history_import(
            &origin,
            ImportInput {
                property: request().property,
                observations,
                coverage: original.coverage,
            },
            "history-original",
        )
        .await;
        assert!(
            history_summary(&origin)
                .await
                .installments
                .iter()
                .all(|row| row.state == InstallmentState::Paid)
        );
        for (index, case) in [SnapshotCase::Reindexed, SnapshotCase::SamePublication]
            .into_iter()
            .enumerate()
        {
            let read = history_read(
                Case::Snapshot(case),
                at + chrono::Duration::minutes(i64::try_from(index).unwrap() + 1),
            )
            .await;
            history_import(
                &origin,
                history_input(read),
                &format!("history-reindexed-{index}"),
            )
            .await;
            let summary = history_summary(&origin).await;
            assert!(
                summary
                    .installments
                    .iter()
                    .all(|row| row.state == InstallmentState::Paid),
                "reindexing one fully paginated source history must not add a second credit"
            );
            assert!(
                !summary
                    .issues
                    .iter()
                    .any(|issue| issue.code == "overallocated_payment")
            );
        }
        let raw = store.snapshot().await.unwrap();
        assert!(originals.iter().all(|row| raw.observations.contains(row)));
        assert_eq!(raw.observations.len(), 8);
        let corrected = history_read(
            Case::Snapshot(SnapshotCase::Corrected),
            at + chrono::Duration::minutes(3),
        )
        .await;
        history_import(
            &origin,
            history_input(corrected),
            "history-same-publication-correction",
        )
        .await;
        assert_eq!(
            history_summary(&origin)
                .await
                .installments
                .iter()
                .find(|row| row.identity.sequence == "000")
                .unwrap()
                .estimated_remaining_cents,
            Some(20000)
        );
        let removed = history_read(
            Case::Snapshot(SnapshotCase::RemovedRow),
            at + chrono::Duration::minutes(4),
        )
        .await;
        history_import(&origin, history_input(removed), "history-removed-row").await;
        assert_eq!(
            history_summary(&origin)
                .await
                .installments
                .iter()
                .find(|row| row.identity.sequence == "001")
                .unwrap()
                .estimated_remaining_cents,
            Some(30000)
        );
        let read = history_read(
            Case::Snapshot(SnapshotCase::DuplicateRows),
            at + chrono::Duration::minutes(5),
        )
        .await;
        history_import(&origin, history_input(read), "history-duplicates").await;
        let summary = history_summary(&origin).await;
        assert!(
            summary
                .issues
                .iter()
                .any(|issue| issue.code == "overallocated_payment")
        );
        assert!(
            summary
                .installments
                .iter()
                .any(|row| row.state == InstallmentState::Contradiction)
        );
        if let Some(binary) = std::env::var_os("PROPERTY_V1_CLI_BINARY") {
            let cli_origin = origin.clone();
            tokio::task::spawn_blocking(move || {
                for command in ["summary", "show"] {
                    let output = std::process::Command::new(&binary)
                        .args(["--url", &cli_origin, command])
                        .env(
                            "PROPERTY_API_TOKEN",
                            "fictional-history-owner-credential-32-characters",
                        )
                        .env_remove("HOME_ASSISTANT_URL")
                        .env_remove("HOME_ASSISTANT_TOKEN")
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "released v1 CLI must decode {command}: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            })
            .await
            .unwrap();
        }
        server.close().await.unwrap();
        syncs.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn history_snapshots_correct_source_rows_without_losing_other_years_receipts_or_returns()
    {
        use crate::{
            api,
            store::Store,
            sync::SyncStore,
            tax::{ledger::ImportInput, reconcile::InstallmentState},
        };
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("ledger.sqlite3"))
            .await
            .unwrap();
        let syncs = SyncStore::open(dir.path().join("sync.sqlite3"))
            .await
            .unwrap();
        let server = api::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(api::Context::new(
                store.clone(),
                syncs.clone(),
                "fictional-history-owner-credential-32-characters",
            )),
        )
        .unwrap();
        let origin = format!("http://{}", server.local_addr());
        let at = Utc::now();
        let original = history_read(Case::Snapshot(SnapshotCase::Original), at).await;
        let mut observations = history_notices(&original.observations);
        observations.extend(original.observations);
        history_import(
            &origin,
            ImportInput {
                property: request().property,
                observations,
                coverage: original.coverage,
            },
            "history-correction-original",
        )
        .await;
        let corrected = history_read(
            Case::Snapshot(SnapshotCase::Corrected),
            at + chrono::Duration::minutes(1),
        )
        .await;
        history_import(&origin, history_input(corrected), "history-corrected").await;
        let summary = history_summary(&origin).await;
        let first = summary
            .installments
            .iter()
            .find(|row| row.identity.sequence == "000")
            .unwrap();
        assert_eq!(
            first.estimated_remaining_cents,
            Some(20000),
            "a corrected source snapshot must replace the old posted credit"
        );
        assert_eq!(first.state, InstallmentState::Open);
        // An older source publication retrieved later cannot restore the old credit.
        let older = history_read(
            Case::Snapshot(SnapshotCase::SamePublication),
            at + chrono::Duration::minutes(2),
        )
        .await;
        history_import(&origin, history_input(older), "history-late-old-source").await;
        let summary = history_summary(&origin).await;
        assert_eq!(
            summary
                .installments
                .iter()
                .find(|row| row.identity.sequence == "000")
                .unwrap()
                .estimated_remaining_cents,
            Some(20000)
        );
        // Scope rollover and a failed paginated read retain the last verified year.
        let outside = history_read(
            Case::Snapshot(SnapshotCase::OutsideScope),
            at + chrono::Duration::minutes(3),
        )
        .await;
        history_import(&origin, history_input(outside), "history-other-year").await;
        let failed = history_read(Case::ChangedSnapshot, at + chrono::Duration::minutes(4)).await;
        assert!(failed.observations.is_empty());
        history_import(&origin, history_input(failed), "history-failed-pagination").await;
        let summary = history_summary(&origin).await;
        assert_eq!(
            summary
                .installments
                .iter()
                .find(|row| row.identity.sequence == "000")
                .unwrap()
                .estimated_remaining_cents,
            Some(20000)
        );
        let stored = store.snapshot().await.unwrap();
        let mut receipt = stored.observations.iter().find(|row| matches!(&row.observation, ObservationData::Payment(payment) if payment.allocations[0].bill.sequence == "000")).unwrap().clone();
        receipt.id = "fictional-separate-receipt".into();
        receipt.evidence.document = "Fictional separate county posting".into();
        let ObservationData::Payment(payment) = &mut receipt.observation else {
            panic!("payment expected")
        };
        payment.reference = "fictional-separate-receipt".into();
        payment.amount_cents = 20000;
        payment.allocations[0].amount_cents = 20000;
        history_import(
            &origin,
            ImportInput {
                property: request().property,
                observations: vec![receipt],
                coverage: Vec::new(),
            },
            "history-separate-receipt",
        )
        .await;
        assert_eq!(
            history_summary(&origin)
                .await
                .installments
                .iter()
                .find(|row| row.identity.sequence == "000")
                .unwrap()
                .state,
            InstallmentState::Paid
        );
        let returned = history_read(
            Case::Snapshot(SnapshotCase::Returned),
            at + chrono::Duration::minutes(5),
        )
        .await;
        history_import(&origin, history_input(returned), "history-returned").await;
        let summary = history_summary(&origin).await;
        assert_eq!(
            summary
                .installments
                .iter()
                .find(|row| row.identity.sequence == "000")
                .unwrap()
                .state,
            InstallmentState::Contradiction
        );
        // Even if a later history snapshot omits the refund, its evidence remains active.
        let refresh = history_read(
            Case::Snapshot(SnapshotCase::Reindexed),
            at + chrono::Duration::minutes(6),
        )
        .await;
        // This identical immutable observation was already imported with its original retrieval time.
        let stored = store.snapshot().await.unwrap();
        let observations = refresh
            .observations
            .into_iter()
            .map(|row| {
                stored
                    .observations
                    .iter()
                    .find(|prior| prior.id == row.id)
                    .cloned()
                    .unwrap_or(row)
            })
            .collect();
        history_import(
            &origin,
            ImportInput {
                property: request().property,
                observations,
                coverage: refresh.coverage,
            },
            "history-after-return",
        )
        .await;
        assert_eq!(
            history_summary(&origin)
                .await
                .installments
                .iter()
                .find(|row| row.identity.sequence == "000")
                .unwrap()
                .state,
            InstallmentState::Contradiction
        );
        server.close().await.unwrap();
        syncs.close().await.unwrap();
        store.close().await.unwrap();
    }

    async fn history_snapshot_legacy_publication_order(legacy_first: bool) {
        use crate::{api, store::Store, sync::SyncStore, tax::reconcile::InstallmentState};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("ledger.sqlite3"))
            .await
            .unwrap();
        let syncs = SyncStore::open(dir.path().join("sync.sqlite3"))
            .await
            .unwrap();
        let server = api::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(api::Context::new(
                store.clone(),
                syncs.clone(),
                "fictional-history-owner-credential-32-characters",
            )),
        )
        .unwrap();
        let origin = format!("http://{}", server.local_addr());
        let at = Utc::now();
        let (legacy, older) = if legacy_first {
            (
                legacy_history(history_read(Case::Snapshot(SnapshotCase::NewerLegacy), at).await),
                history_read(
                    Case::Snapshot(SnapshotCase::OlderPublication),
                    at + chrono::Duration::minutes(1),
                )
                .await,
            )
        } else {
            (
                legacy_history(
                    history_read(
                        Case::Snapshot(SnapshotCase::NewerLegacy),
                        at + chrono::Duration::minutes(1),
                    )
                    .await,
                ),
                history_read(Case::Snapshot(SnapshotCase::OlderPublication), at).await,
            )
        };
        let original_rows = legacy.observations.clone();
        let notices = history_notices(&older.observations);
        let (mut first, second) = if legacy_first {
            (legacy, older)
        } else {
            (older, legacy)
        };
        first.observations.extend(notices);
        history_import(&origin, history_input(first), "publication-order-first").await;
        history_import(&origin, history_input(second), "publication-order-second").await;
        let summary = history_summary(&origin).await;
        let first_installment = summary
            .installments
            .iter()
            .find(|row| row.identity.sequence == "000")
            .unwrap();
        assert_eq!(
            first_installment.state,
            InstallmentState::Contradiction,
            "an older typed snapshot cannot silently replace a newer legacy publication"
        );
        assert!(
            summary
                .issues
                .iter()
                .any(|issue| issue.code == "payment_history_conflict"
                    && issue.observation_ids.contains(&original_rows[0].id)),
            "newer unmatched source evidence must be explicitly visible"
        );
        let stored = store.snapshot().await.unwrap();
        assert!(
            original_rows
                .iter()
                .all(|row| stored.observations.contains(row))
        );
        assert_eq!(stored.observations.len(), 6);
        let refreshed = history_read(
            Case::Snapshot(SnapshotCase::NewerLegacy),
            at + chrono::Duration::minutes(2),
        )
        .await;
        history_import(
            &origin,
            history_input(refreshed),
            "publication-order-verified-refresh",
        )
        .await;
        let resolved = history_summary(&origin).await;
        let first_installment = resolved
            .installments
            .iter()
            .find(|row| row.identity.sequence == "000")
            .unwrap();
        assert_eq!(first_installment.state, InstallmentState::Open);
        assert_eq!(first_installment.estimated_remaining_cents, Some(20000));
        assert!(
            !resolved
                .issues
                .iter()
                .any(|issue| issue.code == "payment_history_conflict")
        );
        server.close().await.unwrap();
        syncs.close().await.unwrap();
        store.close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn history_snapshots_older_first_typed_read_cannot_hide_newer_legacy_evidence() {
        history_snapshot_legacy_publication_order(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn history_snapshots_newer_legacy_import_cannot_be_hidden_by_existing_older_metadata() {
        history_snapshot_legacy_publication_order(false).await;
    }
}

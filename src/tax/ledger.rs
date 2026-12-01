use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

// JSON clients must preserve every cent exactly, including the browser UI.
const MAX_CENTS: i64 = 9_007_199_254_740_991;
pub const MAX_IMPORT_BYTES: usize = 4 * 1024 * 1024;

/// Five digits: two state digits followed by three county digits. Never a ZIP.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct CountyFips(String);

impl CountyFips {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn los_angeles() -> Self {
        Self("06037".to_owned())
    }
}

impl TryFrom<String> for CountyFips {
    type Error = TaxError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 5 && value.bytes().all(|c| c.is_ascii_digit()) {
            Ok(Self(value))
        } else {
            Err(TaxError::Invalid("county_fips must contain five digits"))
        }
    }
}

impl From<CountyFips> for String {
    fn from(value: CountyFips) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct ParcelId(String);

impl ParcelId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for ParcelId {
    type Error = TaxError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if valid_text(&value, 100) {
            Ok(Self(value))
        } else {
            Err(TaxError::Invalid(
                "parcel must be nonempty and at most 100 characters",
            ))
        }
    }
}
impl From<ParcelId> for String {
    fn from(value: ParcelId) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BindingKey {
    pub jurisdiction: CountyFips,
    pub parcel: ParcelId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PropertyBinding {
    pub key: BindingKey,
    pub label: String,
    /// Confirmed by the user against authoritative county parcel evidence.
    pub confirmed_at: DateTime<Utc>,
    pub confirmation: Evidence,
    /// Optional history boundary. Clearing it reveals retained evidence again.
    #[serde(default)]
    pub bought_on: Option<NaiveDate>,
}

impl PropertyBinding {
    pub fn timezone(&self) -> Result<Tz, TaxError> {
        if self.key.jurisdiction == CountyFips::los_angeles() {
            Ok(chrono_tz::America::Los_Angeles)
        } else {
            Err(TaxError::Invalid(
                "the county history timezone is unsupported",
            ))
        }
    }

    pub fn validate_history(&self, now: DateTime<Utc>) -> Result<(), TaxError> {
        if let Some(date) = self.bought_on {
            let today = now.with_timezone(&self.timezone()?).date_naive();
            if date.year() < 1900 || date > today {
                return Err(TaxError::Invalid(
                    "bought_on must be a valid date from 1900 through today in the county timezone",
                ));
            }
            self.history_start()?;
        }
        Ok(())
    }

    /// Annual rolls provide a year, not an exact assessment event date. An
    /// intrayear cutoff excludes that ambiguous year rather than inventing one.
    pub fn first_roll_year(&self) -> Option<i32> {
        self.bought_on
            .map(|date| date.year() + i32::from(date.ordinal() != 1))
    }

    pub fn history_start(&self) -> Result<Option<DateTime<Utc>>, TaxError> {
        self.bought_on
            .map(|date| {
                self.timezone()?
                    .from_local_datetime(
                        &date
                            .and_hms_opt(0, 0, 0)
                            .ok_or(TaxError::Invalid("bought_on is invalid"))?,
                    )
                    .single()
                    .map(|value| value.with_timezone(&Utc))
                    .ok_or(TaxError::Invalid(
                        "bought_on is ambiguous in the county timezone",
                    ))
            })
            .transpose()
    }

    pub fn includes_observation(&self, observation: &Observation) -> bool {
        let Some(date) = self.bought_on else {
            return true;
        };
        if let ObservationData::Assessment(assessment) = &observation.observation {
            return self
                .first_roll_year()
                .is_some_and(|year| i32::from(assessment.fiscal_year) >= year);
        }
        self.timezone().is_ok_and(|zone| {
            observation
                .evidence
                .effective_at
                .with_timezone(&zone)
                .date_naive()
                >= date
        })
    }

    pub fn history_coverage(&self, coverage: &[Coverage]) -> Vec<Coverage> {
        let mut result = coverage.to_vec();
        if let Some(date) = self.bought_on {
            for item in &mut result {
                item.detail.push_str(&format!(" History begins {date} in the county timezone; earlier saved evidence is retained."));
                if item.capability == CoverageCapability::Assessments {
                    if date.ordinal() != 1 && item.status == CoverageStatus::Complete {
                        item.status = CoverageStatus::Partial;
                    }
                    item.detail.push_str(" Annual rolls supply a year, not a precise assessment event date. An intrayear cutoff excludes that year's ambiguous roll; publication time is never substituted for the record date.");
                }
            }
        }
        result
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    County,
    Bank,
    OwnerDocument,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub source: SourceKind,
    pub document: String,
    pub url: Option<String>,
    pub observed_at: DateTime<Utc>,
    pub effective_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BillIdentity {
    pub jurisdiction: CountyFips,
    pub parcel: ParcelId,
    pub fiscal_year: u16,
    pub sequence: String,
    pub source_version: String,
}

impl BillIdentity {
    pub fn binding(&self) -> BindingKey {
        BindingKey {
            jurisdiction: self.jurisdiction.clone(),
            parcel: self.parcel.clone(),
        }
    }
    pub fn same_bill(&self, other: &Self) -> bool {
        self.jurisdiction == other.jurisdiction
            && self.parcel == other.parcel
            && self.fiscal_year == other.fiscal_year
            && self.sequence == other.sequence
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BillKind {
    Annual,
    Supplemental,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Installment {
    pub number: u8,
    pub amount_cents: i64,
    pub due_date: NaiveDate,
    pub delinquent_at: DateTime<Utc>,
    #[schemars(with = "String")]
    pub timezone: Tz,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub identity: BillIdentity,
    pub bill_kind: BillKind,
    pub supersedes: Option<BillIdentity>,
    pub installments: Vec<Installment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Assessment {
    pub fiscal_year: u16,
    pub assessed_value_cents: i64,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub enum BalanceScope {
    Property,
    Bill { bill: BillIdentity },
    Installment { bill: BillIdentity, number: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Balance {
    pub scope: BalanceScope,
    /// None records an explicitly unknown balance, never a zero.
    pub amount_cents: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaymentStatus {
    Submitted,
    BankSettled,
    CountyPosted,
    Reversed,
    Refunded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Allocation {
    pub bill: BillIdentity,
    pub installment: u8,
    pub amount_cents: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Payment {
    /// Receipt references are stable across lifecycle events. County history
    /// rows instead have snapshot-scoped references and explicit membership.
    pub reference: String,
    pub status: PaymentStatus,
    pub amount_cents: i64,
    pub allocations: Vec<Allocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ObservationData {
    Notice(Notice),
    Assessment(Assessment),
    Balance(Balance),
    Payment(Payment),
}

impl ObservationData {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Notice(_) => "notice",
            Self::Assessment(_) => "assessment",
            Self::Balance(_) => "balance",
            Self::Payment(_) => "payment",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub id: String,
    pub binding: BindingKey,
    pub evidence: Evidence,
    pub observation: ObservationData,
}

impl Observation {
    /// Check both the envelope and every embedded bill identity. A provider's
    /// correctly labeled page cannot smuggle evidence for a different parcel.
    pub fn validate_binding(&self, expected: &BindingKey) -> Result<(), TaxError> {
        if &self.binding != expected {
            return Err(TaxError::BindingMismatch);
        }
        match &self.observation {
            ObservationData::Notice(notice) => {
                validate_identity(&notice.identity, expected)?;
                if let Some(prior) = &notice.supersedes {
                    validate_identity(prior, expected)?;
                }
            }
            ObservationData::Balance(balance) => match &balance.scope {
                BalanceScope::Bill { bill } | BalanceScope::Installment { bill, .. } => {
                    validate_identity(bill, expected)?
                }
                BalanceScope::Property => {}
            },
            ObservationData::Payment(payment) => {
                for allocation in &payment.allocations {
                    validate_identity(&allocation.bill, expected)?;
                }
            }
            ObservationData::Assessment(_) => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoverageCapability {
    Notices,
    Assessments,
    Balances,
    Payments,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    Complete,
    Partial,
    Unavailable,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoverageReason {
    SourceLimit,
    BrowserCollectionRequired,
    CollectionFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaymentHistorySource {
    LosAngeles,
}

impl PaymentHistorySource {
    /// Recognize only the collector's immutable envelopes, including releases
    /// that mistook the county's batch-local row number for a receipt reference.
    pub(crate) fn publication(&self, observation: &Observation) -> Option<NaiveDate> {
        let ObservationData::Payment(payment) = &observation.observation else {
            return None;
        };
        let hash = observation
            .id
            .strip_prefix("la-history:")
            .or_else(|| observation.id.strip_prefix("la-history-v2:"))?;
        let legacy_reference = payment
            .reference
            .strip_prefix("la-payment:")
            .is_some_and(|id| {
                id.parse::<u64>().is_ok_and(|value| value > 0)
                    && id.bytes().all(|byte| byte.is_ascii_digit())
            });
        if observation.binding.jurisdiction != CountyFips::los_angeles()
            || observation.evidence.source != SourceKind::County
            || observation.evidence.url.as_deref()
                != Some("https://ttc.lacounty.gov/property-tax-payment-history/")
            || hash.len() != 64
            || !hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || !(legacy_reference || payment.reference == observation.id)
        {
            return None;
        }
        let (date, classification) = observation
            .evidence
            .document
            .strip_prefix("LA county payment history; source snapshot ")?
            .split_once("; ")?;
        if classification.is_empty() {
            return None;
        }
        NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
    }
}

/// A fully paginated source read, scoped only to an actually returned fiscal
/// year. Other years and evidence before the collection's history boundary
/// remain covered by their own previously verified reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaymentHistorySnapshot {
    pub source: PaymentHistorySource,
    pub binding: BindingKey,
    pub fiscal_year: u16,
    pub effective_from: Option<DateTime<Utc>>,
    pub published_on: NaiveDate,
    pub collected_at: DateTime<Utc>,
    pub observation_ids: Vec<String>,
}

impl PaymentHistorySnapshot {
    pub(crate) fn same_scope(&self, other: &Self) -> bool {
        self.source == other.source
            && self.binding == other.binding
            && self.fiscal_year == other.fiscal_year
            && self.effective_from == other.effective_from
    }

    pub(crate) fn order(&self) -> (NaiveDate, DateTime<Utc>) {
        (self.published_on, self.collected_at)
    }

    pub(crate) fn covers(&self, observation: &Observation) -> bool {
        self.binding == observation.binding
            && self
                .effective_from
                .is_none_or(|start| observation.evidence.effective_at >= start)
            && self.source.publication(observation).is_some()
            && matches!(&observation.observation, ObservationData::Payment(payment)
                if !payment.allocations.is_empty() && payment.allocations.iter().all(|allocation|
                    allocation.bill.fiscal_year == self.fiscal_year))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub capability: CoverageCapability,
    pub status: CoverageStatus,
    pub checked_at: DateTime<Utc>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<CoverageReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub payment_history: Vec<PaymentHistorySnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportInput {
    pub property: PropertyBinding,
    pub observations: Vec<Observation>,
    pub coverage: Vec<Coverage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Snapshot {
    pub revision: i64,
    pub property: Option<PropertyBinding>,
    pub observations: Vec<Observation>,
    pub coverage: Vec<Coverage>,
}

#[derive(Debug, Error)]
pub enum TaxError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("observation does not match the confirmed county and parcel")]
    BindingMismatch,
    #[error("the confirmed property cannot be replaced by an import")]
    PropertyChanged,
    #[error("an immutable observation id already has different evidence")]
    ObservationConflict,
    #[error("the ledger changed; create a new preview")]
    RevisionConflict,
    #[error("preview hash does not match this import")]
    PreviewMismatch,
    #[error("idempotency key was already used for another import")]
    IdempotencyConflict,
    #[error("the ledger has reached its observation limit")]
    Capacity,
    #[error("database operation failed")]
    Database(#[from] sqlx::Error),
    #[error("stored evidence could not be decoded")]
    Encoding(#[from] serde_json::Error),
    #[error("database migration failed")]
    Migration(#[from] sqlx::migrate::MigrateError),
}

fn valid_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

pub(crate) fn valid_mail_path(path: &str) -> bool {
    let mut parts = path.split('/');
    let (
        Some(""),
        Some("property-mail-review"),
        Some(instance),
        Some(item),
        Some(revision),
        Some(digest),
        None,
    ) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    )
    else {
        return false;
    };
    uuid::Uuid::try_parse(instance).is_ok_and(|id| id.hyphenated().to_string() == instance)
        && valid_mail_item(item)
        && revision
            .parse::<i64>()
            .is_ok_and(|r| r > 0 && r.to_string() == revision)
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn valid_mail_item(item: &str) -> bool {
    (1..=200).contains(&item.len())
        && item
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn validate_evidence(evidence: &Evidence) -> Result<(), TaxError> {
    if !valid_text(&evidence.document, 500) {
        return Err(TaxError::Invalid(
            "evidence requires a bounded document reference",
        ));
    }
    if let Some(url) = &evidence.url {
        if evidence.source == SourceKind::OwnerDocument && valid_mail_path(url) {
            return Ok(());
        }
        let parsed = url::Url::parse(url)
            .map_err(|_| TaxError::Invalid("evidence URL must use HTTP(S) without credentials"))?;
        if url.len() > 2000
            || !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(TaxError::Invalid(
                "evidence URL must use HTTP(S) without credentials",
            ));
        }
    }
    Ok(())
}

fn validate_identity(identity: &BillIdentity, binding: &BindingKey) -> Result<(), TaxError> {
    if &identity.binding() != binding {
        return Err(TaxError::BindingMismatch);
    }
    if !(1900..=2200).contains(&identity.fiscal_year)
        || !valid_text(&identity.sequence, 100)
        || !valid_text(&identity.source_version, 100)
    {
        return Err(TaxError::Invalid(
            "bill identity requires a valid fiscal year, sequence and source version",
        ));
    }
    Ok(())
}

pub(crate) fn validate_coverage(coverage: &[Coverage]) -> Result<(), TaxError> {
    if coverage.len() > 4 {
        return Err(TaxError::Capacity);
    }
    let mut capabilities = BTreeSet::new();
    for coverage in coverage {
        if !capabilities.insert(&coverage.capability) || !valid_text(&coverage.detail, 1000) {
            return Err(TaxError::Invalid(
                "coverage must be unique and explain its scope",
            ));
        }
        if !coverage.payment_history.is_empty()
            && (coverage.capability != CoverageCapability::Payments
                || coverage.payment_history.len() > 1000)
        {
            return Err(TaxError::Invalid("payment-history scope is invalid"));
        }
        for history in &coverage.payment_history {
            if history.binding.jurisdiction != CountyFips::los_angeles()
                || !(1900..=2200).contains(&history.fiscal_year)
                || history.observation_ids.is_empty()
                || history.observation_ids.len() > 1000
                || history
                    .observation_ids
                    .iter()
                    .any(|id| !valid_text(id, 200))
                || history.published_on
                    > history
                        .collected_at
                        .with_timezone(&chrono_tz::America::Los_Angeles)
                        .date_naive()
            {
                return Err(TaxError::Invalid("payment-history snapshot is invalid"));
            }
        }
    }
    Ok(())
}

impl ImportInput {
    pub fn validate(&self) -> Result<(), TaxError> {
        if serde_json::to_vec(self)?.len() > MAX_IMPORT_BYTES {
            return Err(TaxError::Capacity);
        }
        if !valid_text(&self.property.label, 200) {
            return Err(TaxError::Invalid("property label is required"));
        }
        validate_evidence(&self.property.confirmation)?;
        if self.property.confirmation.source != SourceKind::County {
            return Err(TaxError::Invalid(
                "property confirmation requires county parcel evidence",
            ));
        }
        if self.observations.len() > 1000 || self.coverage.len() > 4 {
            return Err(TaxError::Capacity);
        }
        let mut ids = BTreeMap::new();
        for observation in &self.observations {
            if !valid_text(&observation.id, 200) {
                return Err(TaxError::Invalid("observation id is required"));
            }
            observation.validate_binding(&self.property.key)?;
            if let Some(prior) = ids.insert(&observation.id, observation)
                && prior != observation
            {
                return Err(TaxError::ObservationConflict);
            }
            validate_evidence(&observation.evidence)?;
            match &observation.observation {
                ObservationData::Notice(notice) => {
                    if let Some(prior) = &notice.supersedes
                        && (!prior.same_bill(&notice.identity) || prior == &notice.identity)
                    {
                        return Err(TaxError::Invalid(
                            "a superseding notice must identify another version of the same bill",
                        ));
                    }
                    if notice.installments.is_empty() || notice.installments.len() > 12 {
                        return Err(TaxError::Invalid("notice must have bounded installments"));
                    }
                    let mut numbers = BTreeSet::new();
                    for item in &notice.installments {
                        if item.number == 0
                            || !(0..=MAX_CENTS).contains(&item.amount_cents)
                            || !numbers.insert(item.number)
                            || item
                                .delinquent_at
                                .with_timezone(&item.timezone)
                                .date_naive()
                                < item.due_date
                        {
                            return Err(TaxError::Invalid(
                                "installment amounts, numbers or deadlines are invalid",
                            ));
                        }
                    }
                }
                ObservationData::Assessment(item) => {
                    if !(1900..=2200).contains(&item.fiscal_year)
                        || !(0..=MAX_CENTS).contains(&item.assessed_value_cents)
                        || !valid_text(&item.description, 1000)
                    {
                        return Err(TaxError::Invalid("assessment is invalid"));
                    }
                }
                ObservationData::Balance(item) => {
                    if item
                        .amount_cents
                        .is_some_and(|amount| !(0..=MAX_CENTS).contains(&amount))
                    {
                        return Err(TaxError::Invalid(
                            "balance must be a nonnegative exact JSON amount",
                        ));
                    }
                    match &item.scope {
                        BalanceScope::Property => {}
                        BalanceScope::Bill { .. } => {}
                        BalanceScope::Installment { number, .. } => {
                            if *number == 0 {
                                return Err(TaxError::Invalid(
                                    "installment number must be positive",
                                ));
                            }
                        }
                    }
                }
                ObservationData::Payment(item) => {
                    if !valid_text(&item.reference, 200)
                        || !(1..=MAX_CENTS).contains(&item.amount_cents)
                        || item.allocations.len() > 100
                    {
                        return Err(TaxError::Invalid("payment reference or amount is invalid"));
                    }
                    let mut total = 0_i64;
                    let mut targets = BTreeSet::new();
                    for allocation in &item.allocations {
                        if allocation.installment == 0
                            || !(1..=MAX_CENTS).contains(&allocation.amount_cents)
                            || !targets.insert((&allocation.bill, allocation.installment))
                        {
                            return Err(TaxError::Invalid("payment allocations are invalid"));
                        }
                        total = total
                            .checked_add(allocation.amount_cents)
                            .ok_or(TaxError::Invalid("payment allocation overflow"))?;
                    }
                    if total > item.amount_cents {
                        return Err(TaxError::Invalid(
                            "payment allocations exceed the payment amount",
                        ));
                    }
                    if item.status == PaymentStatus::CountyPosted
                        && observation.evidence.source != SourceKind::County
                    {
                        return Err(TaxError::Invalid("county posting requires county evidence"));
                    }
                }
            }
        }
        validate_coverage(&self.coverage)
    }
}

pub(crate) fn validate_payment_history(
    coverage: &[Coverage],
    property: &PropertyBinding,
    observations: &BTreeMap<String, Observation>,
) -> Result<(), TaxError> {
    for history in coverage.iter().flat_map(|source| &source.payment_history) {
        if history.binding != property.key {
            return Err(TaxError::BindingMismatch);
        }
        let mut ids = BTreeSet::new();
        for id in &history.observation_ids {
            let row = observations
                .get(id)
                .ok_or(TaxError::Invalid("payment-history member is missing"))?;
            if !ids.insert(id)
                || row.binding != history.binding
                || history.source.publication(row) != Some(history.published_on)
                || history
                    .effective_from
                    .is_some_and(|start| row.evidence.effective_at < start)
                || !matches!(&row.observation, ObservationData::Payment(payment)
                    if payment.allocations.iter().all(|allocation| allocation.bill.fiscal_year == history.fiscal_year))
            {
                return Err(TaxError::Invalid(
                    "payment-history member does not match its scope",
                ));
            }
        }
    }
    Ok(())
}

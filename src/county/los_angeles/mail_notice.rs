//! Review one privately selected Mail scan. Only the notice itself can become
//! ledger evidence. Balances, payment history and county coverage have other owners.
use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::America::Los_Angeles;
use ha_mail_reference::ScanReference;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    county::los_angeles::tax_collector::{ain, cents},
    store::{Preview, build_preview},
    tax::ledger::{
        BalanceScope, BillIdentity, BillKind, CountyFips, Evidence, ImportInput, Installment,
        Notice, Observation, ObservationData, Snapshot, SourceKind, TaxError,
    },
};

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailScan {
    /// Existing Property evidence accepts any UUID, including nil in older imports.
    #[serde(flatten)]
    pub source: ScanReference<Uuid>,
    pub expected_ocr_sha256: Option<String>,
    pub pages: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MailReviewRequest {
    pub scan: MailScan,
    pub confirmed: Option<PrintedTerms>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrintedTerms {
    pub notice_date: NaiveDate,
    pub installments: [PrintedInstallment; 2],
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrintedInstallment {
    pub amount: String,
    pub due_date: NaiveDate,
    /// County-local date and time as printed, including the cutoff time.
    pub delinquent_at: NaiveDateTime,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MailReview {
    Unrecognized,
    ParcelMismatch,
    SourceChanged,
    NeedsReview(ScannedBill),
    AlreadyRecorded {
        notice: Notice,
        notice_date: NaiveDate,
    },
    Conflict,
    Ready {
        preview: Box<Preview>,
    },
}

/// The coupon repeats the assessor's number, tax year and bill sequence. A
/// second distinct identity anywhere on the pages makes the scan ambiguous.
fn coupon_identity(line: &str) -> Option<(String, u16, String)> {
    let row = line
        .strip_prefix("ASSESSOR'S ID.NO.:")
        .unwrap_or(line)
        .trim();
    let parts: Vec<_> = row.split_whitespace().collect();
    let [book, page, parcel, year, sequence, ..] = parts.as_slice() else {
        return None;
    };
    if !(5..=6).contains(&parts.len())
        || [
            (*book, 4),
            (*page, 3),
            (*parcel, 3),
            (*year, 2),
            (*sequence, 3),
        ]
        .iter()
        .any(|(value, n)| value.len() != *n || !value.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some((
        format!("{book}{page}{parcel}"),
        year.parse().ok()?,
        sequence.to_string(),
    ))
}

fn fiscal_year(line: &str) -> Option<u16> {
    let (_, years) =
        line.split_once("SUPPLEMENTAL SECURED PROPERTY TAX FOR FISCAL YEAR JULY 1, ")?;
    let (start, end) = years.trim().split_once(" TO JUNE 30, ")?;
    let start = start.parse::<u16>().ok()?;
    ((1900..=2199).contains(&start) && end.trim().parse() == Ok(start + 1)).then_some(start)
}

fn coupon_amount(lines: &[&str], label: &str) -> Option<i64> {
    let amounts: BTreeSet<_> = lines
        .windows(2)
        .filter(|pair| pair[0] == label)
        .map(|pair| cents(pair[1]).ok().filter(|amount| *amount >= 0))
        .collect();
    if amounts.len() == 1 {
        amounts.first().copied().flatten()
    } else {
        None
    }
}

/// Keep a missing field distinct from conflicting or unreadable printed evidence.
#[derive(Default, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "source", content = "value", rename_all = "snake_case")]
pub enum DateHint<T> {
    #[default]
    Missing,
    Unclear,
    Scan(T),
    Recorded(T),
}

impl<T: Copy + Eq> DateHint<T> {
    fn observe(&mut self, next: Option<T>) {
        match (&*self, next) {
            (Self::Missing, Some(value)) => *self = Self::Scan(value),
            (Self::Scan(a), Some(b)) if *a == b => {}
            _ => *self = Self::Unclear,
        }
    }

    fn use_recorded(&mut self, value: T) {
        if matches!(self, Self::Missing) {
            *self = Self::Recorded(value);
        }
    }
}

#[derive(Default, Serialize, Deserialize, JsonSchema)]
pub struct ReviewDates {
    pub notice: DateHint<NaiveDate>,
    pub due: [DateHint<NaiveDate>; 2],
    pub cutoff: [DateHint<NaiveDateTime>; 2],
}

fn printed_date(value: &str) -> Option<NaiveDate> {
    ["%m/%d/%Y", "%m/%d/%y", "%m-%d-%Y", "%m-%d-%y", "%Y-%m-%d"]
        .iter()
        .filter_map(|format| NaiveDate::parse_from_str(value, format).ok())
        .find(|v| (1900..=2199).contains(&chrono::Datelike::year(v)))
}

fn printed_cutoff(value: &str) -> Option<NaiveDateTime> {
    let (day, time) = value.split_once(' ')?;
    let time = time.trim().replace("P.M.", "PM").replace("A.M.", "AM");
    let time = ["%I:%M %p", "%H:%M"]
        .iter()
        .find_map(|format| chrono::NaiveTime::parse_from_str(&time, format).ok())?;
    Some(printed_date(day)?.and_time(time))
}

/// County OCR may keep a labeled cell on its line or move its value to the next.
fn labeled_value<'a>(line: &'a str, next: &'a str, label: &str) -> Option<&'a str> {
    let suffix = line.strip_prefix(label)?;
    if !suffix.is_empty() && !suffix.starts_with([':', ' ', '\t']) {
        return None;
    }
    let suffix = suffix.trim_start();
    let value = suffix.strip_prefix(':').unwrap_or(suffix).trim();
    Some(if value.is_empty() { next } else { value })
}

fn date_hints(lines: &[&str]) -> ReviewDates {
    let mut dates = ReviewDates::default();
    for (i, &line) in lines.iter().enumerate() {
        let tail = &lines[i + 1..];
        let next = tail.first().copied().unwrap_or("");
        // This county form puts the mailing date immediately after its print and
        // authorization numbers. Elsewhere a mailing deadline can refer to payment.
        if i >= 2
            && lines[i - 2].starts_with("PRINT NO.")
            && lines[i - 1].contains("AUTH. NO.")
            && let Some(value) = labeled_value(line, next, "MAILED BY")
        {
            dates.notice.observe(printed_date(value));
        }
        for label in ["BILL DATE", "NOTICE DATE", "DATE ISSUED", "DATE MAILED"] {
            if let Some(value) = labeled_value(line, next, label) {
                dates.notice.observe(printed_date(value));
            }
        }
        let labels = [
            (
                "1ST INSTALLMENT DUE",
                "1ST INSTALLMENT DUE DATE",
                "1ST INSTALLMENT DELINQUENT AFTER",
            ),
            (
                "2ND INSTALLMENT DUE",
                "2ND INSTALLMENT DUE DATE",
                "2ND INSTALLMENT DELINQUENT AFTER",
            ),
        ];
        for (number, (coupon, due, cutoff)) in labels.into_iter().enumerate() {
            if line == coupon && tail.get(1) == Some(&"PAYMENT DUE") {
                dates.due[number].observe(tail.get(2).and_then(|s| printed_date(s)));
            }
            if let Some(value) = labeled_value(line, next, due) {
                dates.due[number].observe(printed_date(value));
            }
            if let Some(value) = labeled_value(line, next, cutoff) {
                dates.cutoff[number].observe(printed_cutoff(value));
            }
        }
        // The two summary headers and their date column are ordered first, second.
        if line == "FIRST INSTALLMENT TAXES DUE" && next == "SECOND INSTALLMENT TAXES DUE" {
            for (n, hint) in dates.due.iter_mut().enumerate() {
                hint.observe(tail.get(n + 1).and_then(|value| printed_date(value)));
            }
        }
    }
    dates
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct ScannedBill {
    pub parcel: String,
    pub fiscal_year: u16,
    pub sequence: String,
    pub amounts: [Option<i64>; 2],
    pub dates: ReviewDates,
    pub ocr_sha256: String,
}

fn identify(scan: &MailScan, ocr_sha256: String) -> Option<ScannedBill> {
    let text = scan.pages.join("\n").to_ascii_uppercase();
    let lines: Vec<_> = text.lines().map(str::trim).collect();
    let years: BTreeSet<_> = lines.iter().filter_map(|line| fiscal_year(line)).collect();
    let identities: BTreeSet<_> = lines
        .iter()
        .filter_map(|line| coupon_identity(line))
        .collect();
    if !text.contains("LOS ANGELES COUNTY")
        || !text.contains("SECURED PROPERTY TAX BILL")
        || !text.contains("ASSESSOR'S ID")
        || years.len() != 1
        || identities.len() != 1
    {
        return None;
    }
    let (parcel, coupon_year, sequence) = identities.into_iter().next()?;
    let fiscal_year = *years.first()?;
    (coupon_year == fiscal_year % 100 && sequence != "000").then(|| ScannedBill {
        ocr_sha256,
        parcel,
        fiscal_year,
        sequence,
        dates: date_hints(&lines),
        amounts: [
            coupon_amount(&lines, "1ST INSTALLMENT DUE"),
            coupon_amount(&lines, "2ND INSTALLMENT DUE"),
        ],
    })
}

impl PrintedTerms {
    fn ledger_terms(
        self,
        now: DateTime<Utc>,
    ) -> Result<(DateTime<Utc>, Vec<Installment>), TaxError> {
        let at_local = |date| {
            Los_Angeles
                .from_local_datetime(&date)
                .single()
                .map(|value| value.to_utc())
                .ok_or(TaxError::Invalid(
                    "the printed local date or cutoff time is ambiguous",
                ))
        };
        let effective_at = at_local(self.notice_date.into())?;
        if effective_at > now {
            return Err(TaxError::Invalid("the notice date is in the future"));
        }
        let mut installments = Vec::with_capacity(2);
        for (number, printed) in [1, 2].into_iter().zip(self.installments) {
            let amount_cents = cents(&printed.amount).map_err(|_| {
                TaxError::Invalid("enter the printed amount with two decimal places")
            })?;
            installments.push(Installment {
                number,
                amount_cents,
                due_date: printed.due_date,
                delinquent_at: at_local(printed.delinquent_at)?,
                timezone: Los_Angeles,
            });
        }
        Ok((effective_at, installments))
    }
}

pub fn review(
    snapshot: &Snapshot,
    request: MailReviewRequest,
    now: DateTime<Utc>,
) -> Result<MailReview, TaxError> {
    let MailReviewRequest { scan, confirmed } = request;
    if scan.pages.len() > 256 || scan.pages.iter().map(String::len).sum::<usize>() > 1024 * 1024 {
        return Err(TaxError::Invalid(
            "mail scan reference or OCR exceeds review limits",
        ));
    }
    let property = snapshot.property.as_ref().ok_or(TaxError::Invalid(
        "confirm the Property parcel before reviewing a scan",
    ))?;
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(&scan.pages)?));
    if scan
        .expected_ocr_sha256
        .as_ref()
        .is_some_and(|expected| *expected != digest)
    {
        return Ok(MailReview::SourceChanged);
    }
    let Some(mut bill) = identify(&scan, digest) else {
        return Ok(MailReview::Unrecognized);
    };
    if property.key.jurisdiction != CountyFips::los_angeles()
        || ain(property.key.parcel.as_str()).ok().as_deref() != Some(bill.parcel.as_str())
    {
        return Ok(MailReview::ParcelMismatch);
    }
    let mut identity = BillIdentity {
        jurisdiction: property.key.jurisdiction.clone(),
        parcel: property.key.parcel.clone(),
        fiscal_year: bill.fiscal_year,
        sequence: bill.sequence.clone(),
        // The county uses this identity until a revised bill supplies a version.
        source_version: "unversioned".into(),
    };
    let Some(terms) = confirmed else {
        // A single recorded supplemental notice can supply dates absent on its copy.
        // Contradictory printed values stay unresolved, and a new bill gets no defaults.
        let mut notices = snapshot
            .observations
            .iter()
            .filter_map(|o| match &o.observation {
                ObservationData::Notice(n) if n.identity.same_bill(&identity) => {
                    Some((n, &o.evidence))
                }
                _ => None,
            });
        if let Some((notice, evidence)) = notices.next()
            && notices.next().is_none()
            && notice.bill_kind == BillKind::Supplemental
            && notice.installments.len() == 2
        {
            if evidence.source == SourceKind::OwnerDocument
                && evidence
                    .url
                    .as_deref()
                    .is_some_and(|url| url.starts_with("/property-mail-review/"))
            {
                bill.dates.notice.use_recorded(
                    evidence
                        .effective_at
                        .with_timezone(&Los_Angeles)
                        .date_naive(),
                );
            }
            for (n, number) in [1, 2].into_iter().enumerate() {
                if let Some(part) = notice.installments.iter().find(|i| i.number == number) {
                    bill.dates.due[n].use_recorded(part.due_date);
                    bill.dates.cutoff[n]
                        .use_recorded(part.delinquent_at.with_timezone(&Los_Angeles).naive_local());
                }
            }
        }
        return Ok(MailReview::NeedsReview(bill));
    };
    if scan.expected_ocr_sha256.is_none() {
        return Err(TaxError::Invalid(
            "review this exact scan before confirming its terms",
        ));
    }
    let (effective_at, installments) = terms.ledger_terms(now)?;
    let path = format!(
        "/property-mail-review/{}/{}",
        scan.source.instance_id, scan.source.item_id
    );
    let key = hex::encode(Sha256::digest(path.as_bytes()));
    let pinned_path = format!("{path}/{}/{}", scan.source.revision, bill.ocr_sha256);
    let observation_id = format!("mail-notice:{key}");
    let mut existing = None;
    for observation in &snapshot.observations {
        let ObservationData::Notice(notice) = &observation.observation else {
            continue;
        };
        if observation.id == observation_id && !notice.identity.same_bill(&identity) {
            return Ok(MailReview::Conflict);
        }
        if !notice.identity.same_bill(&identity) {
            continue;
        }
        if notice.bill_kind != BillKind::Supplemental
            || notice.installments.len() != 2
            || !installments
                .iter()
                .all(|item| notice.installments.contains(item))
        {
            return Ok(MailReview::Conflict);
        }
        existing = Some((notice, observation.evidence.effective_at));
    }
    if let Some((notice, effective)) = existing {
        return Ok(MailReview::AlreadyRecorded {
            notice: notice.clone(),
            notice_date: effective.with_timezone(&Los_Angeles).date_naive(),
        });
    }
    // Earlier county credits or balances can establish a version even while the
    // paper notice is missing. Attach the notice to that exact obligation.
    let mut prior_versions = BTreeSet::new();
    for observation in &snapshot.observations {
        match &observation.observation {
            ObservationData::Payment(payment) => prior_versions.extend(
                payment
                    .allocations
                    .iter()
                    .map(|value| &value.bill)
                    .filter(|bill| bill.same_bill(&identity)),
            ),
            ObservationData::Balance(balance) => {
                if let BalanceScope::Bill { bill } | BalanceScope::Installment { bill, .. } =
                    &balance.scope
                    && bill.same_bill(&identity)
                {
                    prior_versions.insert(bill);
                }
            }
            _ => {}
        }
    }
    if prior_versions.len() > 1 {
        return Ok(MailReview::Conflict);
    }
    if let Some(prior) = prior_versions.first() {
        identity = (*prior).clone();
    }
    let input = ImportInput {
        property: property.clone(),
        observations: vec![Observation {
            id: observation_id,
            binding: property.key.clone(),
            evidence: Evidence {
                source: SourceKind::OwnerDocument,
                document: "Supplemental secured property tax bill scanned in Mail".into(),
                url: Some(pinned_path),
                observed_at: now,
                effective_at,
            },
            observation: ObservationData::Notice(Notice {
                identity,
                bill_kind: BillKind::Supplemental,
                supersedes: None,
                installments,
            }),
        }],
        coverage: vec![],
    };
    Ok(MailReview::Ready {
        preview: Box::new(build_preview(snapshot, input)?),
    })
}

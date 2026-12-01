//! Parse the visible result of the ordinary browser inquiry, never its session.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::America::Los_Angeles;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    county::los_angeles::tax_collector::cents,
    tax::{
        ledger::{
            Balance, BalanceScope, CountyFips, Coverage, CoverageCapability, CoverageReason,
            CoverageStatus, Evidence, ImportInput, Observation, ObservationData, Snapshot,
            SourceKind, TaxError,
        },
        reconcile::reconcile,
    },
};

pub const INQUIRY_URL: &str = "https://vcheck.ttc.lacounty.gov/proptax.php";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserBalancePage {
    /// Visible text from the inquiry result, not HTML, cookies, or auth state.
    pub text: String,
}

fn invalid() -> TaxError {
    TaxError::Invalid(
        "County inquiry must match the confirmed parcel, known bills and installments",
    )
}

fn parcel(value: &str) -> Result<String, TaxError> {
    if value.len() > 20
        || !value
            .bytes()
            .all(|value| value.is_ascii_digit() || matches!(value, b'-' | b' '))
    {
        return Err(invalid());
    }
    let value: String = value
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(char::from)
        .collect();
    if value.len() != 10 {
        return Err(invalid());
    }
    Ok(value)
}

fn amounts<const N: usize>(block: &str, label: &str) -> Result<[i64; N], TaxError> {
    block
        .match_indices(label)
        .map(|(position, _)| {
            block[position + label.len()..]
                .split_whitespace()
                .next()
                .ok_or_else(invalid)
                .and_then(|value| cents(value).map_err(|_| invalid()))
        })
        .collect::<Result<Vec<_>, _>>()?
        .try_into()
        .map_err(|_| invalid())
}

fn observation(
    snapshot: &Snapshot,
    binding: &crate::tax::ledger::BindingKey,
    data: Balance,
    effective_at: DateTime<Utc>,
    observed_at: DateTime<Utc>,
) -> Result<Observation, TaxError> {
    let observation = ObservationData::Balance(data);
    let digest = Sha256::digest(serde_json::to_vec(&(binding, effective_at, &observation))?);
    let value = Observation {
        id: format!("la-browser-balance:{}", hex::encode(digest)),
        binding: binding.clone(),
        evidence: Evidence {
            source: SourceKind::County,
            document: format!(
                "County property tax inquiry; source snapshot {}",
                effective_at.with_timezone(&Los_Angeles).date_naive()
            ),
            url: Some(INQUIRY_URL.into()),
            observed_at,
            effective_at,
        },
        observation,
    };
    if let Some(prior) = snapshot
        .observations
        .iter()
        .find(|prior| prior.id == value.id)
    {
        if prior.binding != value.binding
            || prior.observation != value.observation
            || prior.evidence.effective_at != effective_at
            || prior.evidence.source != SourceKind::County
            || prior.evidence.url.as_deref() != Some(INQUIRY_URL)
        {
            return Err(invalid());
        }
        // Rereading the same published snapshot does not create fresh evidence.
        return Ok(prior.clone());
    }
    Ok(value)
}

pub fn import_page(
    snapshot: &Snapshot,
    page: &BrowserBalancePage,
    observed_at: DateTime<Utc>,
) -> Result<ImportInput, TaxError> {
    if page.text.len() > 4 * 1024 * 1024 {
        return Err(TaxError::Capacity);
    }
    let property = snapshot.property.clone().ok_or_else(invalid)?;
    if property.key.jurisdiction != CountyFips::los_angeles() {
        return Err(invalid());
    }
    let expected_parcel = parcel(property.key.parcel.as_str())?;
    let text = page.text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.contains("Property Tax Payment Inquiry")
        || text.matches("Last updated ").count() != 1
        || text.matches("Tax Status:").count() != 1
        || text
            .split_once("Tax Status: ")
            .and_then(|(_, status)| status.split_whitespace().next())
            != Some("CURRENT")
    {
        return Err(invalid());
    }
    let published = text
        .split_once("Last updated ")
        .ok_or_else(invalid)?
        .1
        .split_once("Assessor ID Number:")
        .ok_or_else(invalid)?
        .0
        .trim();
    let date = NaiveDate::parse_from_str(published, "%A %B %e, %Y").map_err(|_| invalid())?;
    let last_year = u16::try_from(date.year() + 1).map_err(|_| invalid())?;
    if date > observed_at.with_timezone(&Los_Angeles).date_naive() {
        return Err(invalid());
    }
    let effective_at = Los_Angeles
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).ok_or_else(invalid)?)
        .single()
        .ok_or_else(invalid)?
        .with_timezone(&Utc);
    let projection = reconcile(snapshot, observed_at);
    let mut bills = BTreeMap::new();
    for bill in projection
        .bills
        .iter()
        .filter(|bill| !bill.superseded && !bill.missing_notice)
    {
        if bill
            .installments
            .iter()
            .map(|installment| installment.number)
            .collect::<Vec<_>>()
            != [1, 2]
            || bills
                .insert(
                    (
                        bill.identity.fiscal_year % 100,
                        bill.identity.sequence.clone(),
                    ),
                    (
                        bill.identity.clone(),
                        bill.installments
                            .iter()
                            .map(|installment| installment.amount_cents)
                            .collect::<Vec<_>>()
                            .try_into()
                            .map_err(|_| invalid())?,
                    ),
                )
                .is_some()
        {
            return Err(invalid());
        }
    }
    let mut seen = BTreeSet::new();
    let mut observations = Vec::new();
    let mut total = 0_i64;
    for block in text.split("Assessor ID Number:").skip(1) {
        let (ain, year) = block.split_once(" Year: ").ok_or_else(invalid)?;
        if parcel(ain.trim())? != expected_parcel {
            return Err(invalid());
        }
        let (year, sequence) = year.split_once(" Seq. No.: ").ok_or_else(invalid)?;
        let year = year.trim().parse::<u16>().map_err(|_| invalid())?;
        let sequence = sequence.split_whitespace().next().ok_or_else(invalid)?;
        let (identity, expected_tax): &(crate::tax::ledger::BillIdentity, [i64; 2]) = bills
            .get(&(year, sequence.to_owned()))
            .ok_or_else(invalid)?;
        if identity.fiscal_year > last_year || !seen.insert(identity.clone()) {
            return Err(invalid());
        }
        if block.matches("Installment ").count() != 2 {
            return Err(invalid());
        }
        let (_, columns) = block
            .split_once(" Installment 1 Installment 2 ")
            .ok_or_else(invalid)?;
        let values = amounts::<2>(columns, "Balance Due")?;
        let taxes = amounts::<2>(columns, "Tax Amount")?;
        let totals = amounts::<2>(columns, "Total Due")?;
        let paid = amounts::<2>(columns, "Paid Amount")?;
        let [penalty] = amounts::<1>(columns, "Penalty Amount")?;
        let [cost] = amounts::<1>(columns, "Pen/Cost Amount")?;
        if &taxes != expected_tax
            || values.iter().any(|value| *value < 0)
            || taxes
                .into_iter()
                .zip([penalty, cost])
                .zip(totals)
                .zip(paid)
                .zip(values)
                .any(|((((tax, charge), total), paid), balance)| {
                    charge < 0
                        || tax.checked_add(charge) != Some(total)
                        || paid < 0
                        || total.checked_sub(paid) != Some(balance)
                })
        {
            return Err(invalid());
        }
        let mut bill_total = 0_i64;
        for (number, amount) in [1, 2].into_iter().zip(values) {
            bill_total = bill_total.checked_add(amount).ok_or_else(invalid)?;
            observations.push(observation(
                snapshot,
                &property.key,
                Balance {
                    scope: BalanceScope::Installment {
                        bill: identity.clone(),
                        number,
                    },
                    amount_cents: Some(amount),
                },
                effective_at,
                observed_at,
            )?);
        }
        total = total.checked_add(bill_total).ok_or_else(invalid)?;
        observations.push(observation(
            snapshot,
            &property.key,
            Balance {
                scope: BalanceScope::Bill {
                    bill: identity.clone(),
                },
                amount_cents: Some(bill_total),
            },
            effective_at,
            observed_at,
        )?);
    }
    let first_year = seen
        .iter()
        .map(|identity| identity.fiscal_year)
        .min()
        .ok_or_else(invalid)?;
    if bills
        .values()
        .map(|(bill, _)| bill)
        .filter(|bill| (first_year..=last_year).contains(&bill.fiscal_year))
        .any(|bill| !seen.contains(bill))
    {
        return Err(invalid());
    }
    observations.push(observation(
        snapshot,
        &property.key,
        Balance {
            scope: BalanceScope::Property,
            amount_cents: Some(total),
        },
        effective_at,
        observed_at,
    )?);
    let result = ImportInput {
        property,
        observations,
        coverage: vec![Coverage {
            capability: CoverageCapability::Balances,
            status: CoverageStatus::Partial,
            checked_at: observed_at,
            detail: format!(
                "Ordinary county browser inquiry, source snapshot {date}; every displayed bill and installment matched the confirmed ledger. Retrieval does not change the source publication date or establish lifetime coverage."
            ),
            reason: Some(CoverageReason::SourceLimit),
            payment_history: Vec::new(),
        }],
    };
    result.validate()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use crate::{
        county::los_angeles::balance::{BrowserBalancePage, import_page},
        tax::{
            ledger::{BillIdentity, ImportInput, ObservationData, ParcelId, Snapshot},
            reconcile::{InstallmentState, reconcile},
        },
    };
    use chrono::{DateTime, Duration, Utc};

    fn now() -> DateTime<Utc> {
        "2026-11-30T21:00:00Z".parse().unwrap()
    }

    fn snapshot() -> Snapshot {
        let mut input: ImportInput =
            serde_json::from_str(include_str!("../../../tests/fixtures/import.example.json"))
                .unwrap();
        input.property.key.parcel = ParcelId::try_from("0000000001".to_owned()).unwrap();
        let key = input.property.key.clone();
        let bind = |identity: &mut BillIdentity| {
            identity.parcel = key.parcel.clone();
            identity.fiscal_year = 2026;
            identity.sequence = if identity.sequence == "ANNUAL" {
                "000"
            } else {
                "010"
            }
            .into();
        };
        input.observations.retain(|observation| {
            matches!(
                observation.observation,
                ObservationData::Notice(_) | ObservationData::Payment(_)
            )
        });
        for observation in &mut input.observations {
            observation.binding = key.clone();
            match &mut observation.observation {
                ObservationData::Notice(notice) => bind(&mut notice.identity),
                ObservationData::Payment(payment) => {
                    for allocation in &mut payment.allocations {
                        bind(&mut allocation.bill)
                    }
                }
                _ => unreachable!(),
            }
        }
        Snapshot {
            revision: 1,
            property: Some(input.property),
            observations: input.observations,
            coverage: input.coverage,
        }
    }

    fn page() -> BrowserBalancePage {
        BrowserBalancePage {
            text: include_str!("../../../tests/fixtures/county-inquiry.example.txt").into(),
        }
    }

    #[test]
    fn browser_inquiry_is_bound_historical_evidence_not_a_fresh_zero() {
        let mut snapshot = snapshot();
        let original = snapshot.observations.clone();
        let imported = import_page(&snapshot, &page(), now()).unwrap();
        assert_eq!(imported.observations.len(), 7);
        assert!(
            imported
                .observations
                .iter()
                .all(|observation| observation.evidence.effective_at
                    == "2026-11-25T08:00:00Z".parse::<DateTime<Utc>>().unwrap())
        );
        snapshot.observations.extend(imported.observations.clone());
        snapshot.coverage = imported.coverage;
        let projection = reconcile(&snapshot, now());
        assert_eq!(projection.known_balance_cents, None);
        assert!(
            projection
                .installments
                .iter()
                .filter(|installment| installment.number == 1)
                .all(|installment| installment.state == InstallmentState::Paid)
        );
        assert_eq!(
            &snapshot.observations[..original.len()],
            original.as_slice()
        );
        let reread = import_page(&snapshot, &page(), now() + Duration::hours(6)).unwrap();
        assert_eq!(reread.observations, imported.observations);
    }

    #[test]
    fn changed_parcel_dates_amounts_and_unknown_bills_are_rejected() {
        let source = page().text;
        for text in [
            source.replace("0000-000-001", "0000-000-002"),
            source.replace("Wednesday November 25, 2026", "Tuesday December 1, 2026"),
            source.replacen("Tax Amount  $600.00", "Tax Amount  $601.00", 1),
            source.replacen("Balance Due $600.00", "Balance Due $599.00", 1),
            source.replace("Seq. No.: 010", "Seq. No.: 999"),
            source.replace("Tax Status: CURRENT", "Tax Status: DEFAULTED"),
            source.replace("Tax Status: CURRENT", "Tax Status: CURRENTLY_UNKNOWN"),
            source.replace("Last updated", "Date unknown"),
        ] {
            assert!(import_page(&snapshot(), &BrowserBalancePage { text }, now()).is_err());
        }
    }
}

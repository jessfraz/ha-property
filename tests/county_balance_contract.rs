use std::sync::Arc;

use property::{
    api::{self, Context},
    county::los_angeles::balance::BrowserBalancePage,
    store::{ApplyRequest, Preview, Store},
    sync::SyncStore,
    tax::ledger::{BalanceScope, BillIdentity, ImportInput, ObservationData, ParcelId},
};

const OWNER: &str = "fictional-county-inquiry-owner-token-000000000000000";
const PAGE: &str = include_str!("fixtures/county-inquiry.example.txt");

async fn setup() -> (
    tempfile::TempDir,
    Store,
    SyncStore,
    dropshot::HttpServer<Arc<Context>>,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("ledger.sqlite3"))
        .await
        .unwrap();
    let syncs = SyncStore::open(dir.path().join("sync.sqlite3"))
        .await
        .unwrap();
    let mut input: ImportInput =
        serde_json::from_str(include_str!("fixtures/import.example.json")).unwrap();
    input.property.key.parcel = ParcelId::try_from("0000000001".to_owned()).unwrap();
    let binding = input.property.key.clone();
    let bind = |bill: &mut BillIdentity| {
        bill.parcel = binding.parcel.clone();
        bill.fiscal_year = 2026;
        bill.sequence = if bill.sequence == "ANNUAL" {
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
        observation.binding = binding.clone();
        match &mut observation.observation {
            ObservationData::Notice(notice) => bind(&mut notice.identity),
            ObservationData::Payment(payment) => {
                for allocation in &mut payment.allocations {
                    bind(&mut allocation.bill);
                }
            }
            _ => unreachable!(),
        }
    }
    let preview = store.preview(input).await.unwrap();
    store
        .apply(ApplyRequest {
            preview,
            if_match: 0,
            idempotency_key: "county-contract-notices".into(),
        })
        .await
        .unwrap();
    let server = api::start(
        "127.0.0.1:0".parse().unwrap(),
        Arc::new(Context::new(store.clone(), syncs.clone(), OWNER)),
    )
    .unwrap();
    (dir, store, syncs, server)
}

#[tokio::test]
async fn inquiry_rejects_reversed_missing_and_duplicate_installment_headings() {
    let (_dir, store, syncs, server) = setup().await;
    let endpoint = format!(
        "http://{}/v1/imports/county-balance-preview",
        server.local_addr()
    );
    let original = store.snapshot().await.unwrap();
    let client = reqwest::Client::new();
    for heading in [
        "Installment 2    Installment 1",
        "Installment 1    Installment 1",
        "Installment 1    Installment 20",
        "",
    ] {
        let response = client
            .post(&endpoint)
            .bearer_auth(OWNER)
            .json(&BrowserBalancePage {
                text: PAGE.replacen("Installment 1    Installment 2", heading, 1),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "unexpected headings: {heading}");
        assert_eq!(store.snapshot().await.unwrap(), original);
    }
    server.close().await.unwrap();
    syncs.close().await.unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn inquiry_rejects_penalties_and_costs_that_do_not_match_the_total() {
    let (_dir, store, syncs, server) = setup().await;
    let endpoint = format!(
        "http://{}/v1/imports/county-balance-preview",
        server.local_addr()
    );
    let original = store.snapshot().await.unwrap();
    let client = reqwest::Client::new();
    for text in [
        PAGE.replacen("Penalty Amount $0.00", "Penalty Amount $1.00", 1),
        PAGE.replacen("Pen/Cost Amount $0.00", "Pen/Cost Amount $1.00", 1),
        PAGE.replacen("Penalty Amount $0.00", "", 1),
        PAGE.replacen("Pen/Cost Amount $0.00", "", 1),
        PAGE.replacen("Penalty Amount $0.00", "Penalty Amount $-1.00", 1),
        PAGE.replacen(
            "Penalty Amount $0.00",
            "Penalty Amount $92233720368547758.07",
            1,
        ),
    ] {
        let response = client
            .post(&endpoint)
            .bearer_auth(OWNER)
            .json(&BrowserBalancePage { text })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(store.snapshot().await.unwrap(), original);
    }
    server.close().await.unwrap();
    syncs.close().await.unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn inquiry_preserves_valid_penalties_costs_and_partial_payment_balances() {
    let (_dir, store, syncs, server) = setup().await;
    let original = store.snapshot().await.unwrap();
    let text = PAGE
        .replacen("Penalty Amount $0.00", "Penalty Amount $30.00", 1)
        .replacen("Pen/Cost Amount $0.00", "Pen/Cost Amount $20.00", 1)
        .replacen(
            "Total Due $600.00     Total Due $600.00",
            "Total Due $630.00     Total Due $620.00",
            1,
        )
        .replacen("Paid Amount $600.00", "Paid Amount $100.00", 1)
        .replacen(
            "Balance Due $0.00     Balance Due $600.00",
            "Balance Due $530.00     Balance Due $620.00",
            1,
        );
    let response = reqwest::Client::new()
        .post(format!(
            "http://{}/v1/imports/county-balance-preview",
            server.local_addr()
        ))
        .bearer_auth(OWNER)
        .json(&BrowserBalancePage { text })
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let preview: Preview = response.json().await.unwrap();
    assert_eq!(preview.added, 7);
    assert_eq!(store.snapshot().await.unwrap(), original);
    for observation in &preview.input.observations {
        assert_eq!(
            observation.evidence.effective_at,
            "2026-11-25T08:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        let ObservationData::Balance(balance) = &observation.observation else {
            panic!("inquiry must only produce balance evidence");
        };
        let expected = match &balance.scope {
            BalanceScope::Property => 145_000,
            BalanceScope::Bill { bill } if bill.sequence == "000" => 115_000,
            BalanceScope::Bill { .. } => 30_000,
            BalanceScope::Installment { bill, number: 1 } if bill.sequence == "000" => 53_000,
            BalanceScope::Installment { bill, number: 2 } if bill.sequence == "000" => 62_000,
            BalanceScope::Installment { number: 1, .. } => 0,
            BalanceScope::Installment { number: 2, .. } => 30_000,
            _ => unreachable!(),
        };
        assert_eq!(balance.amount_cents, Some(expected));
    }
    server.close().await.unwrap();
    syncs.close().await.unwrap();
    store.close().await.unwrap();
}

// A scan can complete an already allocated bill. Preserve that version even
// when the scanner supplies another source ID, and never create a second debt.
#[test]
fn original_flat_scan_contract_rejects_unknown_and_duplicate_fields() {
    use property::county::los_angeles::mail_notice::MailScan;

    let fields = r#""instance_id":"00000000-0000-0000-0000-000000000000","item_id":"archived","revision":7,"expected_ocr_sha256":null,"pages":[]"#;
    let original = format!("{{{fields}}}");
    let scan: MailScan = serde_json::from_str(&original).unwrap();
    assert_eq!(serde_json::to_string(&scan).unwrap(), original);
    for extra in [r#""other":null"#, r#""item_id":"changed""#] {
        for json in [
            format!("{{{fields},{extra}}}"),
            format!("{{{extra},{fields}}}"),
        ] {
            assert!(serde_json::from_str::<MailScan>(&json).is_err());
        }
    }
}

#[tokio::test]
async fn mail_review_is_parcel_bound_and_preserves_existing_payment_allocations() {
    use chrono_tz::America::Los_Angeles;
    use property::county::los_angeles::mail_notice::{
        DateHint, MailReview, MailReviewRequest, MailScan, PrintedInstallment, PrintedTerms,
    };
    const OCR: &str = "LOS ANGELES COUNTY\nSUPPLEMENTAL\nSECURED PROPERTY TAX BILL\nSUPPLEMENTAL SECURED PROPERTY TAX FOR FISCAL YEAR JULY 1, 2026 TO JUNE 30, 2027\nASSESSOR'S ID. NO. YR SEQ\n0000 000 001 26 010 01\n1ST INSTALLMENT DUE\n$54.32\n2ND INSTALLMENT DUE\n$54.31";
    let (_dir, store, syncs, server) = setup().await;
    let api = format!(
        "http://{}/v1/imports/mail-notice-review",
        server.local_addr()
    );
    let client = reqwest::Client::new();
    let before = store.snapshot().await.unwrap();
    let existing = before
        .observations
        .iter()
        .find_map(|item| match &item.observation {
            ObservationData::Notice(n) if n.identity.sequence == "010" => Some(n),
            _ => None,
        })
        .unwrap();
    let confirmed = || PrintedTerms {
        notice_date: "2025-08-21".parse().unwrap(),
        installments: existing
            .installments
            .iter()
            .map(|i| PrintedInstallment {
                amount: format!("{}.{:02}", i.amount_cents / 100, i.amount_cents % 100),
                due_date: i.due_date,
                delinquent_at: i.delinquent_at.with_timezone(&Los_Angeles).naive_local(),
            })
            .collect::<Vec<_>>()
            .try_into()
            .ok()
            .unwrap(),
    };
    let request = |text: &str, confirmed: Option<PrintedTerms>| MailReviewRequest {
        scan: MailScan {
            source: ha_mail_reference::ScanReference {
                instance_id: uuid::Uuid::nil(),
                item_id: "fixture-scan".to_owned().try_into().unwrap(),
                revision: 7.try_into().unwrap(),
            },
            expected_ocr_sha256: confirmed.as_ref().map(|_| {
                use sha2::{Digest, Sha256};
                hex::encode(Sha256::digest(serde_json::to_vec(&[text]).unwrap()))
            }),
            pages: vec![text.into()],
        },
        confirmed,
    };
    let review = async |r: MailReviewRequest| {
        client
            .post(&api)
            .bearer_auth(OWNER)
            .json(&r)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<MailReview>()
            .await
            .unwrap()
    };
    assert!(matches!(
        review(request("other mail", None)).await,
        MailReview::Unrecognized
    ));
    assert!(matches!(
        review(request(&format!("{OCR}\n0000 000 002 26 010 11"), None)).await,
        MailReview::Unrecognized
    ));
    assert!(matches!(
        review(request(&OCR.replace("001 26", "002 26"), None)).await,
        MailReview::ParcelMismatch
    ));
    assert!(matches!(
        review(request(OCR, None)).await,
        MailReview::NeedsReview(bill) if bill.amounts == [Some(5432), Some(5431)]
    ));
    let ambiguously_dated = format!(
        "{OCR}\nFIRST INSTALLMENT TAXES DUE\nSECOND INSTALLMENT TAXES DUE\n12/10/26\n04/12/27\n1ST INSTALLMENT DUE DATE 12/20/26"
    );
    let MailReview::NeedsReview(hints) = review(request(&ambiguously_dated, None)).await else {
        panic!("the selected recorded bill should be reviewable");
    };
    assert!(matches!(hints.dates.notice, DateHint::Missing));
    assert!(matches!(hints.dates.due[0], DateHint::Unclear));
    assert!(matches!(hints.dates.due[1], DateHint::Scan(d) if d.to_string() == "2027-04-12"));
    assert!(matches!(hints.dates.cutoff[0], DateHint::Recorded(_)));
    let county_print =
        format!("{OCR}\nPRINT NO.:\nEXAMPLE AUTH. NO.: EXAMPLE\nMAILED BY: 08-21-26");
    assert!(
        matches!(review(request(&county_print, None)).await, MailReview::NeedsReview(bill)
        if matches!(bill.dates.notice, DateHint::Scan(d) if d.to_string() == "2026-08-21"))
    );
    let new_bill = OCR.replace("26 010", "26 012");
    let MailReview::NeedsReview(hints) = review(request(&new_bill, None)).await else {
        panic!("new supplemental bill should be reviewable");
    };
    assert!(matches!(hints.dates.notice, DateHint::Missing));
    assert!(matches!(hints.dates.cutoff[0], DateHint::Missing));
    let mut stale = request(OCR, Some(confirmed()));
    stale.scan.pages[0].push_str("\nReplacement scan");
    assert!(matches!(review(stale).await, MailReview::SourceChanged));
    let mut receipt_only = before.clone();
    receipt_only.observations.retain(|o| !matches!(&o.observation, ObservationData::Notice(n) if n.identity == existing.identity));
    // The fixture has a shared payment. Give the supplemental allocation an
    // explicit county version so a new default identity would lose its credit.
    let mut bound = existing.identity.clone();
    bound.source_version = "county-credit-version".into();
    let mut linked = false;
    for o in &mut receipt_only.observations {
        if let ObservationData::Payment(payment) = &mut o.observation {
            for allocation in &mut payment.allocations {
                if allocation.bill == existing.identity {
                    allocation.bill = bound.clone();
                    linked = true;
                }
            }
        }
    }
    assert!(linked);
    let MailReview::Ready { preview } = property::county::los_angeles::mail_notice::review(
        &receipt_only,
        request(OCR, Some(confirmed())),
        chrono::Utc::now(),
    )
    .unwrap() else {
        panic!("expected a notice for the existing obligation");
    };
    assert!(
        matches!(&preview.input.observations[0].observation,ObservationData::Notice(n) if n.identity == bound)
    );
    let mut conflict = confirmed();
    conflict.installments[1].amount = "0.01".into();
    assert!(matches!(
        review(request(OCR, Some(conflict))).await,
        MailReview::Conflict
    ));
    assert!(
        matches!(review(request(OCR,Some(confirmed()))).await, MailReview::AlreadyRecorded { notice, .. } if &notice == existing)
    );
    assert_eq!(store.snapshot().await.unwrap(), before);
    let next = OCR.replace("26 010", "26 012");
    let MailReview::Ready { preview } = review(request(&next, Some(confirmed()))).await else {
        panic!("expected a reviewable new bill")
    };
    assert_eq!(preview.added, 1);
    let observation = &preview.input.observations[0];
    assert_eq!(
        observation.id,
        "mail-notice:3b8280a955d87b47342b41889a2c3f6bb0e07c932ff3833b30b5a20bf1b15563"
    );
    assert_eq!(
        observation.evidence.url.as_deref(),
        Some(
            "/property-mail-review/00000000-0000-0000-0000-000000000000/fixture-scan/7/ebc3fac0f4ca48d294fc3c47227998ead29c1e57a9decbb352b7b77ff09563cc"
        )
    );
    let receipt = store
        .apply(ApplyRequest {
            if_match: preview.revision,
            preview: *preview,
            idempotency_key: "mail-scan-reviewed".into(),
        })
        .await
        .unwrap();
    assert_eq!(receipt.added, 1);
    let after = store.snapshot().await.unwrap();
    assert_eq!(after.coverage, before.coverage);
    assert!(
        before
            .observations
            .iter()
            .all(|o| after.observations.contains(o))
    );
    assert!(matches!(
        review(request(&next, Some(confirmed()))).await,
        MailReview::AlreadyRecorded { .. }
    ));
    assert_eq!(store.snapshot().await.unwrap(), after);
    server.close().await.unwrap();
    syncs.close().await.unwrap();
    store.close().await.unwrap();
}

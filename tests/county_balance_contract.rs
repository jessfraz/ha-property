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

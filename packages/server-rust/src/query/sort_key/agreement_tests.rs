//! Every path that orders query rows orders them the same way (TG-SORT-001): the bounded
//! scan, the `Sort` vertex, the page cursor and the live window, alone and through
//! `QueryService`; and no value a client writes panics the live window's sort.

#![allow(clippy::used_underscore_binding)]

use std::collections::BTreeSet;
use std::sync::Arc;

use proptest::prelude::*;
use topgun_core::hlc::Timestamp;
use topgun_core::messages::base::{
    ChangeEventType, PredicateNode, PredicateOp, Query, SortDirection, SortField,
};
use topgun_core::messages::query::{QuerySubMessage, QuerySubPayload};
use topgun_core::messages::Message;
use tower::ServiceExt;

use super::order_tests::{any_value, direction, edge_number, template};
use super::SortKey;
use crate::dag::executor::{VecDequeInbox, VecDequeOutbox};
use crate::dag::processors::{
    inject_key, CursorProcessorSupplier, ScanProcessorSupplier, SortProcessorSupplier,
};
use crate::dag::types::{Processor, ProcessorContext, ProcessorSupplier};
use crate::network::config::ConnectionConfig;
use crate::network::connection::{ConnectionKind, ConnectionRegistry, OutboundMessage};
use crate::query::cursor::build_next_cursor;
use crate::query::full_scan_pager::FullScanPager;
use crate::query::window::LiveWindow;
use crate::service::domain::crdt::rmpv_to_value;
use crate::service::domain::predicate::value_to_rmpv;
use crate::service::domain::query::{QueryRegistry, QueryService};
use crate::service::operation::{service_names, Operation, OperationContext, OperationResponse};
use crate::storage::datastores::NullDataStore;
use crate::storage::factory::RecordStoreFactory;
use crate::storage::impls::StorageConfig;
use crate::storage::key_writer::KeyWriteToken;
use crate::storage::record::RecordValue;
use crate::storage::record_store::CallerProvenance;

type Spec = Vec<(String, SortDirection)>;
type Row = (String, rmpv::Value);

/// A value as the store returns it: the domain the agreement is claimed over.
fn stored(value: &rmpv::Value) -> rmpv::Value {
    value_to_rmpv(&rmpv_to_value(value))
}

fn map(pairs: Vec<(&str, rmpv::Value)>) -> rmpv::Value {
    rmpv::Value::Map(pairs.into_iter().map(|(k, v)| (k.into(), v)).collect())
}

/// A small pool, so that rows tie, with every kind in it.
fn pooled_value() -> impl Strategy<Value = rmpv::Value> {
    prop_oneof![
        3 => Just(rmpv::Value::F64(f64::NAN)),
        1 => Just(rmpv::Value::F64(-f64::NAN)),
        1 => Just(rmpv::Value::F64(f64::INFINITY)),
        1 => Just(rmpv::Value::F64(f64::NEG_INFINITY)),
        1 => Just(rmpv::Value::F64(-0.0)),
        1 => Just(rmpv::Value::from(0)),
        1 => Just(rmpv::Value::F64(0.1)),
        1 => Just(rmpv::Value::F32(0.1)),
        1 => Just(rmpv::Value::from((1i64 << 53) + 1)),
        1 => Just(rmpv::Value::from(1i64 << 53)),
        2 => Just(rmpv::Value::Nil),
        2 => any::<bool>().prop_map(rmpv::Value::Boolean),
        2 => Just(rmpv::Value::from("a")),
        1 => Just(rmpv::Value::from("b")),
        1 => Just(rmpv::Value::Array(vec![1.into()])),
        1 => Just(rmpv::Value::Map(vec![("x".into(), 1.into())])),
        1 => Just(rmpv::Value::Binary(vec![0xff])),
        1 => edge_number().prop_map(rmpv::Value::F64),
        1 => any_value(),
    ]
}

/// A record: usually a map with some of the sort fields, its own `_key` or its own `key`;
/// sometimes a scalar.
fn record() -> impl Strategy<Value = rmpv::Value> {
    let name = || prop::option::of("[abk]{1,2}".prop_map(rmpv::Value::from));
    let fields = (
        prop::option::of(pooled_value()),
        prop::option::of(pooled_value()),
        name(),
        name(),
    )
        .prop_map(|(a, b, own_key, key)| {
            map([("_key", own_key), ("key", key), ("a", a), ("b", b)]
                .into_iter()
                .filter_map(|(field, v)| Some((field, v?)))
                .collect())
        });
    prop_oneof![5 => fields, 1 => pooled_value()].prop_map(|value| stored(&value))
}

fn rows() -> impl Strategy<Value = Vec<Row>> {
    prop::collection::btree_map("[abk]{1,2}", record(), 0..12).prop_map(|m| m.into_iter().collect())
}

/// One or two sort fields, not always distinct; `_value` is what a scalar is wrapped under.
fn spec() -> impl Strategy<Value = Spec> {
    let field = prop::sample::select(vec!["a", "a", "b", "_key", "key", "_value"]);
    prop::collection::vec((field.prop_map(str::to_string), direction()), 1..3)
}

fn ctx() -> ProcessorContext {
    ProcessorContext {
        node_id: "n".to_string(),
        global_processor_index: 0,
        local_processor_index: 0,
        total_parallelism: 1,
        vertex_name: "v".to_string(),
        partition_ids: vec![],
    }
}

/// Runs `items` through one processor to its end.
fn run(mut processor: Box<dyn Processor>, items: Vec<rmpv::Value>) -> Vec<rmpv::Value> {
    let cap = items.len().max(1);
    processor.init(&ctx()).expect("init");
    let mut inbox = VecDequeInbox::new(cap);
    for item in items {
        inbox.push(item);
    }
    let mut outbox = VecDequeOutbox::new(1, cap);
    processor
        .process(0, &mut inbox, &mut outbox)
        .expect("process");
    let mut out: Vec<rmpv::Value> = outbox.drain_bucket(0).collect();
    let mut outbox = VecDequeOutbox::new(1, cap);
    processor.complete(&mut outbox).expect("complete");
    out.extend(outbox.drain_bucket(0));
    out
}

/// The key `inject_key` appended to a row.
fn injected_key(row: &rmpv::Value) -> String {
    let pairs = row.as_map().expect("a row is a map");
    let wrapped = pairs.len() == 2 && pairs[1].0.as_str() == Some("_value");
    let (_, key) = if wrapped {
        &pairs[0]
    } else {
        &pairs[pairs.len() - 1]
    };
    key.as_str().expect("a string key").to_string()
}

fn injected(rows: &[Row]) -> Vec<rmpv::Value> {
    rows.iter().map(|(k, v)| inject_key(k, v.clone())).collect()
}

fn sorted_by_the_dag(spec: &Spec, items: Vec<rmpv::Value>) -> Vec<String> {
    let mut sort = SortProcessorSupplier {
        sort_fields: spec.clone(),
    }
    .get(1);
    let sorted = run(sort.remove(0), items);
    sorted.iter().map(injected_key).collect()
}

/// The pages of `limit` rows a client gets by following cursors, concatenated.
fn paged(spec: &Spec, rows: &[Row], limit: usize) -> Vec<String> {
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970")
            .as_millis(),
    )
    .expect("fits");
    let mut out: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    // A page that repeats a row would not end otherwise.
    while out.len() <= rows.len() {
        let items = match cursor.take() {
            None => injected(rows),
            Some(raw_cursor) => {
                let mut filter = CursorProcessorSupplier {
                    raw_cursor,
                    predicate_hash: 0,
                    sort_hash: 0,
                }
                .get(1);
                run(filter.remove(0), injected(rows))
            }
        };
        let mut page = sorted_by_the_dag(spec, items);
        page.truncate(limit);
        let Some(last) = page.last() else { break };
        let (key, value) = rows.iter().find(|(k, _)| k == last).expect("a row");
        cursor = Some(build_next_cursor(key, value, &template(spec), 0, 0, now_ms));
        out.extend(page);
    }
    out
}

fn window_of(spec: &Spec, limit: Option<usize>) -> LiveWindow {
    let sort = spec
        .iter()
        .map(|(field, direction)| SortField {
            field: field.clone(),
            direction: direction.clone(),
        })
        .collect();
    LiveWindow::new(sort, limit.map(|l| u32::try_from(l).expect("small")))
}

/// The window's in-window keys, in its order.
fn window_page(window: &LiveWindow, limit: Option<usize>) -> Vec<String> {
    let mut ranks: Vec<(usize, String)> = window.ranks().into_iter().map(|(k, i)| (i, k)).collect();
    ranks.sort();
    ranks.truncate(limit.unwrap_or(usize::MAX));
    ranks.into_iter().map(|(_, key)| key).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4_000))]

    #[test]
    fn the_paths_agree(
        rows in rows(),
        spec in spec(),
        limit in prop::option::of(1usize..9),
    ) {
        let mut rows = rows;
        rows.truncate(limit.map_or(usize::MAX, |l| 2 * l));
        let full = sorted_by_the_dag(&spec, injected(&rows));
        let mut page = full.clone();
        page.truncate(limit.unwrap_or(usize::MAX));

        let mut pager = FullScanPager::new(spec.clone(), limit.unwrap_or(rows.len()));
        for (key, value) in &rows {
            pager.push(key, value);
        }
        let scanned: Vec<String> = pager.finish().0.into_iter().map(|(key, _)| key).collect();
        prop_assert_eq!(&scanned, &page, "the bounded scan and the sort vertex");

        let batched = window_of(&spec, limit);
        let _ = batched.apply_batch(rows.iter().map(|(k, v)| (k.as_str(), Some(v), true)));
        prop_assert_eq!(&window_page(&batched, limit), &page, "a window loaded in one batch");
        let one_by_one = window_of(&spec, limit);
        for (key, value) in &rows {
            let _ = one_by_one.apply_mutation(key, Some(value), true);
        }
        prop_assert_eq!(&window_page(&one_by_one, limit), &page, "a window loaded row by row");

        prop_assert_eq!(&paged(&spec, &rows, limit.unwrap_or(1)), &full, "cursor pages");
    }
}

/// Any value at all, a quarter of them `NaN`.
fn hostile_value() -> impl Strategy<Value = rmpv::Value> {
    prop_oneof![
        1 => Just(rmpv::Value::F64(f64::NAN)),
        1 => (0i64..1000).prop_map(rmpv::Value::from),
        2 => any_value(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn no_batch_panics_the_window(
        values in prop_oneof![
            9 => prop::collection::vec(hostile_value(), 21..65),
            1 => prop::collection::vec(hostile_value(), 200),
        ],
        updates in prop::collection::vec((any::<prop::sample::Index>(), hostile_value()), 0..16),
        direction in direction(),
        limit in prop::option::of(1usize..80),
    ) {
        let spec = vec![("v".to_string(), direction)];
        let window = window_of(&spec, limit);
        let mut rows: Vec<Row> = values
            .into_iter()
            .enumerate()
            .map(|(i, v)| (format!("k{i:03}"), map(vec![("v", v)])))
            .collect();
        let _ = window.apply_batch(rows.iter().map(|(k, v)| (k.as_str(), Some(v), true)));
        for (at, value) in updates {
            let row = at.get_mut(&mut rows);
            row.1 = map(vec![("v", value)]);
            let _ = window.apply_mutation(&row.0, Some(&row.1), true);
        }
        // Whatever it tracks, it tracks in order.
        let tracked = window_page(&window, None);
        let keys: Vec<SortKey> = tracked
            .iter()
            .map(|k| {
                let (key, value) = rows.iter().find(|(key, _)| key == k).expect("a row");
                SortKey::new(&spec, value, key)
            })
            .collect();
        prop_assert!(keys.is_sorted());
    }
}

// ---------------------------------------------------------------------------
// Through the service
// ---------------------------------------------------------------------------

const MAP: &str = "kinds";

struct Fixture {
    factory: Arc<RecordStoreFactory>,
    registry: Arc<QueryRegistry>,
    connections: Arc<ConnectionRegistry>,
    service: Arc<QueryService>,
    connection: crate::network::connection::ConnectionId,
    rx: tokio::sync::mpsc::Receiver<OutboundMessage>,
    clock: u64,
}

impl Fixture {
    fn new() -> Self {
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ));
        let registry = Arc::new(QueryRegistry::new());
        let connections = Arc::new(ConnectionRegistry::new());
        let (handle, rx) =
            connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let service = Arc::new(QueryService::new(
            Arc::clone(&registry),
            Arc::clone(&factory),
            Arc::clone(&connections),
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));
        Self {
            factory,
            registry,
            connections,
            service,
            connection: handle.id,
            rx,
            clock: 0,
        }
    }

    /// Stores one record and delivers it to the live subscriptions.
    async fn write(&mut self, key: &str, value: &rmpv::Value) {
        self.clock += 1;
        let record = RecordValue::Lww {
            value: rmpv_to_value(value),
            timestamp: Timestamp {
                millis: self.clock,
                counter: 0,
                node_id: "n".to_string(),
            },
            ttl_ms: None,
        };
        self.factory
            .get_or_create(MAP, topgun_core::hash_to_partition(key))
            .put(
                &KeyWriteToken::for_test(MAP, key),
                key,
                record.clone(),
                CallerProvenance::Client,
            )
            .await
            .expect("put");
        let payload = topgun_core::LWWRecord {
            value: Some(stored(value)),
            timestamp: Timestamp {
                millis: self.clock,
                counter: 0,
                node_id: "n".to_string(),
            },
            ttl_ms: None,
        };
        self.registry
            .deliver_mutation(&self.connections, MAP, key, Some(&payload), None, || 0);
    }

    /// Subscribes, or asks once; the keys of the answer, in its order.
    async fn page(&mut self, query_id: &str, query: Query, snapshot_only: bool) -> Vec<String> {
        self.answer(query_id, query, snapshot_only).await.0
    }

    /// The keys of the answer, in its order, and its cursor.
    async fn answer(
        &mut self,
        query_id: &str,
        query: Query,
        snapshot_only: bool,
    ) -> (Vec<String>, Option<String>) {
        let mut ctx = OperationContext::new(
            1,
            service_names::QUERY,
            Timestamp {
                millis: 1,
                counter: 0,
                node_id: "n".to_string(),
            },
            5_000,
        );
        ctx.connection_id = Some(self.connection);
        let op = Operation::QuerySubscribe {
            ctx,
            payload: QuerySubMessage {
                payload: QuerySubPayload {
                    query_id: query_id.to_string(),
                    map_name: MAP.to_string(),
                    query,
                    fields: None,
                    snapshot_only,
                },
            },
        };
        let payload = match Arc::clone(&self.service)
            .oneshot(op)
            .await
            .expect("answers")
        {
            OperationResponse::Message(msg) => match *msg {
                Message::QueryResp(resp) => resp.payload,
                other => panic!("expected QueryResp, got {other:?}"),
            },
            // The subscribe's task sends the answer after the call returned.
            _ => {
                crate::service::domain::query::recv_query_resp(&mut self.rx, query_id)
                    .await
                    .payload
            }
        };
        assert_eq!(payload.code, None);
        let keys = payload.results.into_iter().map(|e| e.key).collect();
        (keys, payload.next_cursor)
    }

    /// The rows of `query`'s pages, each asked for with the cursor the one before emitted;
    /// stops once there are more than `rows`.
    async fn paged(&mut self, query: &Query, rows: usize) -> Vec<String> {
        let mut paged: Vec<String> = Vec::new();
        let mut cursor = None;
        while paged.len() <= rows {
            let query = Query {
                cursor: cursor.take(),
                ..query.clone()
            };
            let (keys, next) = self.answer("paged", query, true).await;
            paged.extend(keys);
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
        paged
    }

    fn frames(&mut self) -> Vec<Message> {
        let mut out = Vec::new();
        while let Ok(frame) = self.rx.try_recv() {
            let bytes = frame.payload().expect("a message frame");
            out.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
        }
        out
    }

    /// Applies the live frames received so far to the rows a subscriber holds.
    fn fold_into(&mut self, held: &mut BTreeSet<String>) {
        for frame in self.frames() {
            let Message::QueryUpdate { payload } = frame else {
                panic!("expected QueryUpdate, got {frame:?}");
            };
            if payload.change_type == ChangeEventType::LEAVE {
                assert!(held.remove(&payload.key), "a LEAVE of a held row");
            } else {
                held.insert(payload.key);
            }
        }
    }
}

/// One record of every kind, and a few ties.
fn kinds() -> Vec<rmpv::Value> {
    let mut values = vec![
        rmpv::Value::Boolean(true),
        rmpv::Value::Boolean(false),
        rmpv::Value::F64(f64::NEG_INFINITY),
        rmpv::Value::F64(f64::INFINITY),
        rmpv::Value::F64(f64::NAN),
        rmpv::Value::F64(-f64::NAN),
        rmpv::Value::F64(-0.0),
        rmpv::Value::from(0),
        rmpv::Value::F32(0.1),
        rmpv::Value::F64(0.1),
        rmpv::Value::from((1i64 << 53) + 1),
        rmpv::Value::from(1i64 << 53),
        rmpv::Value::from(""),
        rmpv::Value::from("a"),
        rmpv::Value::from("\u{10FFFF}"),
        rmpv::Value::Nil,
        rmpv::Value::Array(vec![1.into()]),
        rmpv::Value::Map(vec![("x".into(), 1.into())]),
        rmpv::Value::Binary(vec![0xff]),
    ];
    values.extend(values.clone().into_iter().step_by(4));
    values
}

#[tokio::test(flavor = "multi_thread")]
async fn the_paths_agree_through_the_service() {
    for direction in [SortDirection::Asc, SortDirection::Desc] {
        let mut fx = Fixture::new();
        // Keys against the order of the kinds, so a tie-break is not the insertion order.
        let mut records: Vec<Row> = kinds()
            .into_iter()
            .rev()
            .enumerate()
            .map(|(i, v)| {
                let record = map(vec![
                    ("all", 1.into()),
                    ("key", "x".into()),
                    ("_key", "0".into()),
                    ("v", v),
                ]);
                (format!("k{i:02}"), record)
            })
            .collect();
        records.push((
            "absent".to_string(),
            map(vec![("all", 1.into()), ("_key", "0".into())]),
        ));
        for (key, value) in &records {
            fx.write(key, value).await;
        }
        let n = u32::try_from(records.len()).expect("small");
        let limit = n.div_ceil(2);
        let sorted = |limit| Query {
            sort: Some(vec![SortField {
                field: "v".to_string(),
                direction: direction.clone(),
            }]),
            limit,
            ..Query::default()
        };
        let filtered = |limit| Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("all".to_string()),
                value: Some(1.into()),
                ..PredicateNode::default()
            }),
            ..sorted(limit)
        };

        let spec = vec![("v".to_string(), direction.clone())];
        let mut expected: Vec<SortKey> = records
            .iter()
            .map(|(k, v)| SortKey::new(&spec, &stored(v), k))
            .collect();
        expected.sort();
        let expected: Vec<String> = expected.into_iter().map(|key| key._key).collect();
        for limit in [None, Some(limit), Some(1), Some(n)] {
            let mut page = expected.clone();
            page.truncate(limit.map_or(usize::MAX, |l| l as usize));
            assert_eq!(
                fx.page("once", sorted(limit), true).await,
                page,
                "{limit:?}"
            );
            assert_eq!(
                fx.page("filtered", filtered(limit), true).await,
                page,
                "{limit:?}"
            );
            let id = format!("live {limit:?}");
            assert_eq!(fx.page(&id, sorted(limit), false).await, page, "{limit:?}");
            assert!(fx.registry.unregister(fx.connection, &id));
        }

        // Paging on with the cursor each page emits gives every row once, through the rows
        // that tie, hold their own `_key` and `key`, or end a page on `NaN`.
        for limit in [1, 3] {
            let paged = fx.paged(&sorted(Some(limit)), expected.len()).await;
            assert_eq!(paged, expected, "pages of {limit}");
        }

        // A live window over the whole set, every row seen once, so nothing it must promote
        // is outside what it retains.
        let mut held: BTreeSet<String> = fx
            .page("live", sorted(Some(limit)), false)
            .await
            .into_iter()
            .collect();
        for (key, value) in records.clone() {
            fx.write(&key, &value).await;
        }
        fx.fold_into(&mut held);
        for mover in ["k00", "k09", "k23"] {
            for value in kinds() {
                let record = map(vec![("all", 1.into()), ("v", value.clone())]);
                fx.write(mover, &record).await;
                fx.fold_into(&mut held);
                let fresh: BTreeSet<String> = fx
                    .page("once", sorted(Some(limit)), true)
                    .await
                    .into_iter()
                    .collect();
                assert_eq!(held, fresh, "{mover} moved to {value:?}");
            }
        }
    }
}

/// The scan ranks the record, not the row it emits: `_value` is no field of a scalar.
#[tokio::test(flavor = "multi_thread")]
async fn the_bounded_scan_ranks_the_record_and_emits_the_row() {
    let mut fx = Fixture::new();
    for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
        fx.write(key, &rmpv::Value::from(n)).await;
    }
    let mut scan = ScanProcessorSupplier {
        map_name: MAP.to_string(),
        factory: Arc::clone(&fx.factory),
        sort_fields: vec![("_value".to_string(), SortDirection::Desc)],
        bounded_limit: Some(1),
    }
    .get(1)
    .remove(0);
    scan.init(&ProcessorContext {
        partition_ids: (0..topgun_core::PARTITION_COUNT).collect(),
        ..ctx()
    })
    .expect("init");
    let mut outbox = VecDequeOutbox::new(1, 16);
    scan.process(0, &mut VecDequeInbox::new(1), &mut outbox)
        .expect("process");
    let rows: Vec<rmpv::Value> = outbox.drain_bucket(0).collect();
    let expected = [("a", 1), ("b", 2)].map(|(k, n)| inject_key(k, rmpv::Value::from(n)));
    assert_eq!(rows, expected);
}

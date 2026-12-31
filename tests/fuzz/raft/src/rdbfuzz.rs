//! RDB as the actual Raft state machine, plus a separate ordered map model.
//! Run these under the same kernel allocation bound as the other groups.

use std::collections::BTreeMap;

use raft::{Body, Config, Event, Frozen, MemStorage, Message, Rsm, SnapshotBuilder, SnapshotData,
           SnapshotReader, StateMachine};
use rdb::{decode_commit, decode_page, Commit, Compare, Error, Mutation, Page, Query, State, Transaction};

use crate::rng::Rng;

const DB: rdb::Id = [1; 16];

fn empty() -> State {
    State::new(DB).unwrap()
}

fn transaction(ops: Vec<Mutation>) -> Transaction {
    Transaction { db: DB, compare: vec![], success: ops, failure: vec![] }
}

fn apply(s: &mut State, index: u64, t: &Transaction) -> Result<Commit, Error> {
    let bytes = t.encode().unwrap();
    assert_eq!(Transaction::decode(&bytes).as_ref(), Some(t));
    let answer = s.apply(index, &bytes);
    assert!(answer.len() <= raft::rsm::MAX_ANSWER);
    decode_commit(&answer).unwrap()
}

fn read(s: &State, q: Query) -> Result<Page, Error> {
    let bytes = q.encode().unwrap();
    assert_eq!(Query::decode(&bytes), Some(q));
    let data = s.query(&bytes);
    assert!(data.len() <= rdb::REPLY_MAX);
    decode_page(&data).unwrap()
}

fn list(prefix: &[u8], after: &[u8], revision: u64, limit: u16) -> Query {
    Query::List { db: DB, prefix: prefix.to_vec(), after: after.to_vec(), revision, limit }
}

fn snapshot(mut f: impl Frozen, width: usize) -> SnapshotData {
    let mut snap = SnapshotBuilder::new();
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        f.write(width, &mut chunk);
        assert!(chunk.len() <= width);
        if chunk.is_empty() { break; }
        assert!(snap.push(&chunk));
    }
    snap.finish()
}

fn restore(s: &mut State, bytes: &[u8]) -> bool {
    let mut b = SnapshotBuilder::new();
    assert!(b.push(bytes));
    s.restore(&mut SnapshotReader::new(&b.finish())).is_ok()
}

fn put(k: &[u8], n: u64) -> Mutation {
    Mutation::Put(k.to_vec(), n.to_le_bytes().to_vec())
}

fn add(k: &[u8], delta: i64) -> Mutation {
    Mutation::Add { key: k.to_vec(), delta, min: 0, max: u64::MAX }
}

fn value(s: &State, k: &[u8]) -> u64 {
    u64::from_le_bytes(s.get(k).unwrap().value.as_ref().try_into().unwrap())
}

fn atomic() -> Result<(), String> {
    let mut s = empty();
    let init = transaction(vec![put(b"cpu", 12), put(b"ram", 32), put(b"admit", 1)]);
    assert_eq!(apply(&mut s, 2, &init).unwrap().changed, 3);
    let mut claim = transaction(vec![put(b"vm/a", 7), add(b"cpu", -8), add(b"ram", -64)]);
    claim.compare = vec![Compare::Created(b"admit".to_vec(), 2), Compare::Modified(b"vm/a".to_vec(), 0),
                         Compare::Value(b"admit".to_vec(), 1u64.to_le_bytes().to_vec()), Compare::Empty(b"vm/".to_vec())];
    claim.failure.push(put(b"lost", 1));
    assert_eq!(apply(&mut s, 3, &claim), Err(Error::Counter));
    assert_eq!(value(&s, b"cpu"), 12);
    assert_eq!(s.keys(), 3);
    assert_eq!(s.revision(), 2);
    claim.success[2] = add(b"ram", -16);
    assert_eq!(apply(&mut s, 7, &claim), Ok(Commit { revision: 7, matched: true, changed: 3 }));
    assert_eq!(apply(&mut s, 8, &claim), Ok(Commit { revision: 8, matched: false, changed: 1 }));
    assert_eq!(apply(&mut s, 9, &claim).unwrap().revision, 8);
    assert_eq!(value(&s, b"cpu"), 4);
    assert_eq!(value(&s, b"ram"), 16);
    assert_eq!((s.get(b"cpu").unwrap().created, s.get(b"cpu").unwrap().modified), (2, 7));
    assert_eq!(apply(&mut s, 11, &transaction(vec![add(b"cpu", i64::MIN)])), Err(Error::Counter));
    assert_eq!(apply(&mut s, 12, &transaction(vec![add(b"missing", 1)])), Err(Error::Counter));
    apply(&mut s, 13, &transaction(vec![put(b"cpu", u64::MAX)])).unwrap();
    assert_eq!(apply(&mut s, 14, &transaction(vec![add(b"cpu", 1)])), Err(Error::Counter));

    // An ABA replacement has the same value and version as the original.
    apply(&mut s, 15, &transaction(vec![Mutation::Delete(b"vm/a".to_vec())])).unwrap();
    apply(&mut s, 16, &transaction(vec![put(b"vm/a", 7)])).unwrap();
    let mut aba = transaction(vec![Mutation::Delete(b"vm/a".to_vec())]);
    aba.compare = vec![Compare::Created(b"vm/a".to_vec(), 7)];
    assert!(!apply(&mut s, 17, &aba).unwrap().matched);
    assert_eq!(s.get(b"vm/a").unwrap().created, 16);
    assert_eq!(apply(&mut s, 16, &init), Err(Error::Stale));
    Ok(())
}

fn isolation() -> Result<(), String> {
    let mut a = empty();
    let mut b = State::new([2; 16]).unwrap();
    let mut t = transaction(vec![put(b"a", 1), put(b"b", 2)]);
    let wire = t.encode().unwrap();
    assert_eq!(apply(&mut b, 1, &t), Err(Error::Foreign));
    assert_eq!(read(&b, list(b"", b"", 0, 5)), Err(Error::Foreign));
    for n in 0..wire.len() {
        assert_eq!(decode_commit(&a.apply(1, &wire[..n])), Some(Err(Error::Invalid)));
    }
    let mut extra = wire.clone();
    extra.push(0);
    assert!(Transaction::decode(&extra).is_none());
    // Malformed *unselected* branch must also fail the entire command.
    t.failure = vec![put(b"x", 8), put(b"y", 9)];
    let mut bad = t.encode().unwrap();
    let pos = bad.len() - 11;
    assert_eq!(bad[pos], b'y');
    bad[pos] = b'x';
    assert_eq!(decode_commit(&a.apply(2, &bad)), Some(Err(Error::Invalid)));
    assert_eq!(a.keys(), 0);
    t.failure[1] = put(b"x", 9);
    assert!(t.encode().is_none());
    assert!(transaction(vec![put(b"", 0)]).encode().is_none());
    assert!(transaction(vec![Mutation::Put(vec![0], vec![0; rdb::VALUE_MAX + 1])]).encode().is_none());
    assert!(transaction((0..4).map(|k| Mutation::Put(vec![k], vec![0; rdb::VALUE_MAX])).collect()).encode().is_none());
    assert!(transaction((0..65).map(|k| put(&[k], 0)).collect()).encode().is_none());
    assert!(list(b"x", b"y", 1, 5).encode().is_none());
    assert!(list(b"", b"k", 0, 5).encode().is_none());

    a.apply(3, &wire);
    let frozen = a.freeze();
    let size = a.size();
    let mut changed = a.clone();
    apply(&mut changed, 4, &transaction(vec![put(b"a", 88)])).unwrap();
    apply(&mut a, 5, &transaction(vec![put(b"b", 99)])).unwrap();
    let snap = snapshot(frozen, 1);
    assert_eq!(snap.len(), size);
    let data = snap.read(0, size as usize);
    assert!(!restore(&mut b, data));
    assert!(restore(&mut a, data));
    assert_eq!((value(&a, b"a"), value(&a, b"b")), (1, 2));
    assert_eq!(value(&changed, b"a"), 88);
    for n in 0..data.len() {
        assert!(!restore(&mut a, &data[..n]));
    }
    for i in [0, 4, 20, 28, 32, 34, 36, 44, 52] {
        let mut bad = data.to_vec();
        bad[i] = if i == 20 { 0 } else { 255 };
        assert!(!restore(&mut a, &bad), "accepted damaged snapshot at {i}");
    }
    let mut dup = data.to_vec();
    dup[32 + 37 + 28] = b'a';
    assert!(!restore(&mut a, &dup));
    assert!(!restore(&mut a, &[data, &[1]].concat()));
    assert_eq!(snapshot(a.freeze(), 31), snap);
    Ok(())
}

fn watch() -> Result<(), String> {
    let mut s = empty();
    let changes = |n: u64| transaction((0..40).map(|i| put(format!("user/{i}").as_bytes(), n)).collect());
    apply(&mut s, 5, &changes(1)).unwrap();
    let old = s.clone();
    apply(&mut s, 8, &transaction(vec![put(b"other", 2)])).unwrap();
    apply(&mut s, 11, &changes(2)).unwrap();
    assert_eq!(apply(&mut s, 12, &changes(2)).unwrap().changed, 0);
    apply(&mut s, 14, &transaction(vec![Mutation::Delete(b"user/0".to_vec())])).unwrap();
    let first = s.watch(b"user/", 0).unwrap();
    assert!(first.more);
    assert_eq!(first.revision, 8);
    assert_eq!(first.batches.len(), 1);
    assert_eq!(first.batches[0].revision, 5);
    assert_eq!(first.batches[0].changes.len(), 40);
    let next = s.watch(b"user/", first.revision).unwrap();
    assert!(!next.more);
    assert_eq!(next.revision, 14);
    assert_eq!(next.batches.len(), 2);
    assert_eq!(next.batches[0].changes.len(), 40);
    assert!(next.batches[1].changes[0].deleted);
    assert_eq!(next.batches[1].changes[0].key.as_ref(), b"user/0");
    assert_eq!(s.watch(b"unused", 0).unwrap().revision, 14);
    assert_eq!(old.watch(b"", 0).unwrap().revision, 5);
    assert_eq!(old.watch(b"", 8).unwrap_err(), rdb::CursorError::Future);
    let saved = snapshot(s.freeze(), 75);
    let mut copy = empty();
    copy.restore(&mut SnapshotReader::new(&saved)).unwrap();
    assert_eq!(copy.watch(b"", 13).unwrap_err(), rdb::CursorError::Compacted);
    assert!(copy.watch(b"", 14).unwrap().batches.is_empty());
    for i in 15..100 { apply(&mut s, i, &changes(i)).unwrap(); }
    assert!(s.watch_floor() > 14);
    assert_eq!(s.watch(b"", 14).unwrap_err(), rdb::CursorError::Compacted);
    for i in 100..400 { apply(&mut s, i, &transaction(vec![put(b"k", i)])).unwrap(); }
    assert_eq!(s.watch_floor(), 143);
    assert_eq!(s.watch(b"k", 143).unwrap().batches[0].revision, 144);
    Ok(())
}

fn placements() -> Result<(), String> {
    use rdb::placement::{account, change, used, Resources};
    let mut s = empty();
    let request = Resources { cpus: 2, mib: 768 };
    let capacity = Resources { cpus: 4, mib: 2048 };
    let claim = |s: &State, vm: &str, id: &str| {
        let mut tx = change(s, vm, id, 0, Some(b"spec"));
        for host in ["a", "b"] {
            account(s, &mut tx, host, request, Some(capacity))?;
        }
        Some(tx)
    };
    let first = claim(&s, "one", "u1").unwrap();
    let race = claim(&s, "two", "u2").unwrap();
    assert!(apply(&mut s, 1, &first).unwrap().matched);
    assert!(!apply(&mut s, 2, &race).unwrap().matched);
    assert!(s.get(b"owners/u2").is_none());
    let alias = claim(&s, "one-alias", "u1").unwrap();
    assert!(!apply(&mut s, 3, &alias).unwrap().matched);
    let next = claim(&s, "two", "u2").unwrap();
    assert!(apply(&mut s, 4, &next).unwrap().matched);
    assert!(claim(&s, "three", "u3").is_none());
    for host in ["a", "b"] {
        let got = used(&s, host).unwrap();
        assert_eq!((got.cpus, got.mib), (4, 1536));
    }
    let mut release = change(&s, "one", "u1", 1, None);
    for host in ["a", "b"] { account(&s, &mut release, host, request, None).unwrap(); }
    assert!(apply(&mut s, 5, &release).unwrap().matched);
    assert!(!apply(&mut s, 6, &release).unwrap().matched);
    let race = claim(&s, "three", "u3").unwrap();
    apply(&mut s, 7, &transaction(vec![put(b"reservations/node/b", 33)])).unwrap();
    assert!(!apply(&mut s, 8, &race).unwrap().matched);
    assert!(s.get(b"resources/vm/three").is_none());
    assert_eq!(used(&s, "a").unwrap().mib, 768);
    let mut copy = empty();
    copy.restore(&mut SnapshotReader::new(&snapshot(s.freeze(), 3))).unwrap();
    assert_eq!(used(&copy, "b").unwrap().cpus, 2);
    Ok(())
}

fn leases() -> Result<(), String> {
    use rdb::lease::{change, Clock};
    let mut s = empty();
    let mut clock = Clock::default();
    let grant = change(&s, "work", "a", 0, Some(2))?;
    assert!(apply(&mut s, 1, &grant).unwrap().matched);
    assert!(!apply(&mut s, 2, &grant).unwrap().matched);
    assert!(change(&s, "work", "b", 1, Some(2)).is_err());
    assert!(change(&s, "work", "a", 1, Some(0)).is_err());
    assert!(clock.poll(&s, 1, 100).is_none());
    assert!(clock.poll(&s, 1, 2099).is_none());
    let expiry = clock.poll(&s, 1, 2100).unwrap();
    let renew = change(&s, "work", "a", 1, Some(2))?;
    assert!(apply(&mut s, 3, &renew).unwrap().matched);
    assert!(!apply(&mut s, 4, &expiry).unwrap().matched);
    assert!(!apply(&mut s, 5, &renew).unwrap().matched);
    let mut fenced = transaction(vec![put(b"guarded", 19)]);
    fenced.compare.push(Compare::Created(b"leases/work".to_vec(), 1));
    assert!(apply(&mut s, 6, &fenced).unwrap().matched);
    assert!(clock.poll(&s, 1, 3000).is_none());
    assert!(clock.poll(&s, 2, 6000).is_none());
    assert!(clock.poll(&s, 2, 7999).is_none());
    let expiry = clock.poll(&s, 2, 8000).unwrap();
    assert!(apply(&mut s, 7, &expiry).unwrap().matched);
    assert_eq!(value(&s, b"system/lease-count"), 0);
    let grant = change(&s, "work", "b", 0, Some(3))?;
    assert!(apply(&mut s, 8, &grant).unwrap().matched);
    assert!(!apply(&mut s, 9, &expiry).unwrap().matched);
    assert!(!apply(&mut s, 10, &fenced).unwrap().matched);
    let revoke = change(&s, "work", "b", 8, None)?;
    assert!(apply(&mut s, 11, &revoke).unwrap().matched);
    assert_eq!(value(&s, b"system/lease-count"), 0);
    for i in 12..140 {
        let grant = change(&s, &format!("job{i}"), "worker", 0, Some(3))?;
        assert!(apply(&mut s, i, &grant).unwrap().matched);
    }
    let full = change(&s, "extra", "worker", 0, Some(3))?;
    assert_eq!(apply(&mut s, 140, &full), Err(Error::Counter));
    assert_eq!(s.prefix(b"leases/", b"").count(), 128);
    Ok(())
}

fn retention() -> Result<(), String> {
    let mut s = empty();
    let mut gc = rdb::retention::Sweep::default();
    for i in 1..=90 {
        let k = format!("operations/{:03}", 100 - i);
        apply(&mut s, i, &transaction(vec![put(k.as_bytes(), i % 2)])).unwrap();
    }
    let mut index = 91;
    let mut raced = false;
    for _ in 0..2 {
        loop {
            let (done, tx) = gc.step(&s, b"operations/", 10, |e| e.value[0] == 1);
            if let Some(tx) = tx {
                if !raced {
                    let Mutation::Delete(k) = &tx.success[0] else { panic!() };
                    apply(&mut s, index, &transaction(vec![put(k, 0)])).unwrap();
                    index += 1;
                    raced = true;
                    assert!(!apply(&mut s, index, &tx).unwrap().matched);
                } else {
                    assert!(apply(&mut s, index, &tx).unwrap().matched);
                }
                index += 1;
            }
            if done { break; }
        }
    }
    assert!(raced);
    assert_eq!(s.keys(), 56);
    for i in 1..=90 {
        let k = format!("operations/{:03}", 100 - i);
        if i % 2 == 0 || i > 70 { assert!(s.get(k.as_bytes()).is_some()); }
    }
    Ok(())
}

fn pages() -> Result<(), String> {
    let mut s = empty();
    for i in 1..=700u64 {
        apply(&mut s, i, &transaction(vec![Mutation::Put(i.to_be_bytes().to_vec(), vec![i as u8; 1000])])).unwrap();
    }
    let page = read(&s, list(&[0], b"", 0, 128)).unwrap();
    assert!(page.more && page.entries.len() < 128);
    let last = page.entries.last().unwrap().key.clone();
    let frozen = s.freeze();
    for i in 1..=699u64 {
        apply(&mut s, 700 + i, &transaction(vec![Mutation::Delete(i.to_be_bytes().to_vec())])).unwrap();
    }
    assert_eq!(s.keys(), 1);
    assert_eq!(read(&s, list(&[0], &last, 700, 128)), Err(Error::Stale));
    let snap = snapshot(frozen, 117);
    assert!(snap.len() > 512 * 1024);
    s.restore(&mut SnapshotReader::new(&snap)).unwrap();
    assert_eq!(s.size(), snap.len());
    assert_eq!(snapshot(s.freeze(), 65536), snap);
    let mut next = 1u64;
    let mut after = Vec::new();
    loop {
        let page = read(&s, list(&[0], &after, 700, 128)).unwrap();
        for row in page.entries {
            assert_eq!(row.key.as_ref(), next.to_be_bytes());
            assert_eq!(row.modified, next);
            after = row.key.to_vec();
            next += 1;
        }
        if !page.more { break; }
    }
    assert_eq!(next, 701);
    Ok(())
}

fn quota() -> Result<(), String> {
    let mut s = empty();
    let large = |i: u64| Mutation::Put(i.to_be_bytes().to_vec(), vec![0; rdb::VALUE_MAX]);
    let n = (rdb::DATA_MAX / (rdb::VALUE_MAX + 28 + 8)) as u64;
    for i in 1..=n {
        apply(&mut s, i, &transaction(vec![large(i)])).unwrap();
    }
    let mut t = transaction(vec![large(n + 1), put(b"marker", 1)]);
    assert_eq!(apply(&mut s, n + 1, &t), Err(Error::Full));
    assert!(s.get(b"marker").is_none());
    t.success[1] = Mutation::Delete(1u64.to_be_bytes().to_vec());
    assert_eq!(apply(&mut s, n + 2, &t).unwrap().changed, 2);
    assert_eq!(s.keys() as u64, n);
    let saved = snapshot(s.freeze(), 32768);
    assert!(saved.len() > (15 << 20) && saved.len() < rdb::replica::SNAPSHOT_REQUIRED);
    let mut copy = empty();
    copy.restore(&mut SnapshotReader::new(&saved)).unwrap();
    assert_eq!(copy.keys(), s.keys());
    assert_eq!(snapshot(copy.freeze(), 65536), saved);
    Ok(())
}

/// A real RSM per voter. Transport is deterministic and storage in memory.
type Member = Rsm<MemStorage, State>;

fn settle(ms: &mut [Member], mut held: Option<&mut Vec<Message>>) -> Vec<(usize, Event)> {
    let mut events = Vec::new();
    for _ in 0..100 {
        let mut wire = Vec::new();
        for (i, m) in ms.iter_mut().enumerate() {
            let out = m.process().unwrap();
            wire.extend(out.messages);
            events.extend(out.events.into_iter().map(|e| (i, e)));
        }
        if wire.is_empty() && ms.iter().all(|m| !m.node().has_ready() && !m.taking_snapshot()) {
            return events;
        }
        for msg in wire {
            if msg.to == 3 && matches!(msg.body, Body::Append { .. } | Body::Snapshot { .. }) {
                if let Some(q) = held.as_mut() {
                    q.push(msg);
                    continue;
                }
            }
            ms[msg.to as usize - 1].step(msg).unwrap();
        }
    }
    panic!("Raft never quiesced")
}

fn group(voters: &[u64]) -> (Vec<Member>, u64) {
    let mut ms: Vec<_> = voters.iter().map(|&id| {
        let mut cfg = Config::new(id);
        if id == 3 { cfg.max_snapshot_bytes = rdb::replica::SNAPSHOT_REQUIRED; }
        Rsm::new(cfg, MemStorage::bootstrap(voters, &[]), empty(), id * 100).unwrap()
    }).collect();
    ms[0].campaign().unwrap();
    settle(&mut ms, None);
    assert_eq!(ms[0].role(), raft::Role::Leader);
    ms[0].register(1).unwrap();
    let client = settle(&mut ms, None).into_iter().find_map(|(i, e)| match e {
        Event::Registered { client, .. } if i == 0 => Some(client),
        _ => None,
    }).unwrap();
    (ms, client)
}

fn replicated() -> Result<(), String> {
    let (mut ms, client) = group(&[1, 2, 3]);
    let init = transaction(vec![put(b"remaining", 4)]).encode().unwrap();
    ms[0].submit(client, 1, &init).unwrap();
    settle(&mut ms, None);
    let mut held = Vec::new();
    let claim = transaction(vec![add(b"remaining", -1), put(b"held", 1)]).encode().unwrap();
    ms[0].submit(client, 2, &claim).unwrap();
    settle(&mut ms, Some(&mut held));
    assert_eq!(value(ms[0].state(), b"remaining"), 3);
    assert_eq!(value(ms[2].state(), b"remaining"), 4);
    let query = Query::Get { db: DB, key: b"remaining".to_vec() }.encode().unwrap();
    ms[2].read(42, query).unwrap();
    let early = settle(&mut ms, Some(&mut held));
    assert!(!early.iter().any(|(i, e)| *i == 2 && matches!(e, Event::Read { .. })));
    for msg in held { ms[2].step(msg).unwrap(); }
    let late = settle(&mut ms, None);
    assert!(late.into_iter().any(|(i, e)| match e {
        Event::Read { request: 42, answer } if i == 2 =>
            decode_page(&answer).unwrap().unwrap().entries[0].value.as_ref() == 3u64.to_le_bytes(),
        _ => false,
    }));
    ms[0].transfer_leader(2).unwrap();
    settle(&mut ms, None);
    assert_eq!(ms[1].role(), raft::Role::Leader);
    // Retry an acknowledged command with its original session and sequence.
    ms[1].submit(client, 2, &claim).unwrap();
    settle(&mut ms, None);
    for m in &ms {
        assert_eq!(value(m.state(), b"remaining"), 3);
        assert_eq!(m.state().revision(), ms[0].state().revision());
    }
    Ok(())
}

// Voter three has exactly the minimum snapshot budget. Isolate it long
// enough for the other two to compact, then reconnect without the log.
fn snapshot_catchup() -> Result<(), String> {
    let (mut ms, client) = group(&[1, 2, 3]);
    ms[0].set_snapshot_floor(256);
    let mut held = Vec::new();
    for seq in 1..=100 {
        let wire = transaction(vec![put(b"latest", seq)]).encode().unwrap();
        ms[0].submit(client, seq, &wire).unwrap();
        settle(&mut ms, Some(&mut held));
    }
    assert!(ms[0].node().storage().snapshot_meta().index > 0);
    assert!(ms[2].state().get(b"latest").is_none());
    // Deliver the first delayed Append so the leader learns the old index.
    ms[2].step(held.remove(0)).unwrap();
    for _ in 0..50 {
        ms[0].tick();
        settle(&mut ms, None);
        if ms[0].state().revision() == ms[2].state().revision() { break; }
    }
    assert!(ms[2].node().storage().snapshot_meta().index > 0);
    assert_eq!(value(ms[2].state(), b"latest"), 100);
    assert!(ms.iter().all(|m| m.stats().snapshots_given_up == 0));
    Ok(())
}

fn restart() -> Result<(), String> {
    let (mut ms, client) = group(&[1]);
    ms[0].set_snapshot_floor(256);
    let first = transaction(vec![put(b"n", 0)]).encode().unwrap();
    ms[0].submit(client, 1, &first).unwrap();
    settle(&mut ms, None);
    let inc = transaction(vec![add(b"n", 1)]).encode().unwrap();
    for seq in 2..=100 {
        ms[0].submit(client, seq, &inc).unwrap();
        settle(&mut ms, None);
    }
    let old = ms.pop().unwrap();
    assert!(old.node().storage().snapshot_meta().index > 0);
    let index = old.state().revision();
    ms.push(Rsm::new(Config::new(1), old.into_store(), empty(), 2).unwrap());
    ms[0].campaign().unwrap();
    settle(&mut ms, None);
    ms[0].submit(client, 100, &inc).unwrap();
    settle(&mut ms, None);
    assert_eq!(value(ms[0].state(), b"n"), 99);
    assert_eq!(ms[0].state().revision(), index);
    Ok(())
}

/// Check the actual module envelope too. Membership precedes the KV stream
/// and must never be installed independently of a successful restore.
fn instance_snapshot() -> Result<(), String> {
    use rdb::replica::{Answer, Command, Replica};
    let mut m = Replica::default();
    let init = Command::Init { db: DB, name: "control".into(), host: "a".into(), member: 1 };
    let apply = |s: &mut Replica, index: u64, op: &Command| {
        let wire = op.encode();
        assert_eq!(Command::decode(&wire).unwrap().encode(), wire);
        Answer::decode(&s.apply(index, &wire)).unwrap()
    };
    assert_eq!(apply(&mut m, 1, &init), Answer::Member(1));
    let add = Command::Add { host: "b".into(), member: 2 };
    assert_eq!(apply(&mut m, 2, &add), Answer::Member(2));
    let t = transaction(vec![put(b"first", 1), put(b"second", 2)]);
    let cmd = Command::Txn(t.encode().unwrap());
    assert!(matches!(apply(&mut m, 5, &cmd), Answer::Txn(reply)
        if decode_commit(&reply) == Some(Ok(Commit { matched: true, revision: 5, changed: 2 }))));
    let remove = |member| Command::Remove { host: "b".into(), member };
    assert_eq!(apply(&mut m, 6, &remove(4)), Answer::Refused);
    // Whichever proposal wins, removal and a budget for that member
    // cannot both succeed. A pending unbind still requires the member.
    let mut race = m.clone();
    let reserve = Command::Reserve { members: vec![("b".into(), 2)],
        txn: transaction(vec![put(b"capacity/b", 9)]).encode().unwrap() };
    let retire = Command::Retire { host: "b".into(), member: 2 };
    assert!(matches!(apply(&mut race, 7, &reserve), Answer::Txn(_)));
    assert_eq!(apply(&mut race, 8, &retire), Answer::Refused);
    let release = transaction(vec![Mutation::Delete(b"capacity/b".to_vec()), put(b"unbinding/b/v",1)]);
    apply(&mut race, 9, &Command::Txn(release.encode().unwrap()));
    assert_eq!(apply(&mut race, 10, &retire), Answer::Refused);
    let unbind = transaction(vec![Mutation::Delete(b"unbinding/b/v".to_vec())]);
    apply(&mut race, 11, &Command::Txn(unbind.encode().unwrap()));
    assert_eq!(apply(&mut race, 12, &retire), Answer::Member(2));
    assert_eq!(apply(&mut race, 13, &reserve), Answer::Refused);
    assert!(race.database().unwrap().get(b"capacity/b").is_none());
    // A restore holds off even a transaction already queued when the
    // first import chunk commits. Recovery through a snapshot keeps it.
    let mut importing = m.clone();
    let begin = Command::Restore(transaction(vec![put(rdb::replica::RESTORING, 1)]).encode().unwrap());
    assert!(matches!(apply(&mut importing, 7, &begin), Answer::Txn(_)));
    let mut reboot = Replica::default();
    reboot.restore(&mut SnapshotReader::new(&snapshot(importing.freeze(), 83))).unwrap();
    assert_eq!(apply(&mut reboot, 8, &cmd), Answer::Refused);
    let finish = Command::Restore(transaction(vec![Mutation::Delete(rdb::replica::RESTORING.to_vec())]).encode().unwrap());
    assert!(matches!(apply(&mut reboot, 9, &finish), Answer::Txn(_)));
    assert!(matches!(apply(&mut reboot, 10, &cmd), Answer::Txn(_)));
    let freeze = m.freeze();
    assert_eq!(apply(&mut m, 7, &remove(2)), Answer::Member(2));
    let mut copy = Replica::default();
    copy.restore(&mut SnapshotReader::new(&snapshot(freeze, 3))).unwrap();
    assert_eq!(copy.members().member("b").unwrap().id, 2);
    let saved = snapshot(m.freeze(), 79);
    let bytes = saved.read(0, saved.len() as usize);
    assert_eq!(bytes.len() as u64, saved.len());
    for end in 0..bytes.len() {
        let mut builder = SnapshotBuilder::new();
        assert!(builder.push(&bytes[..end]));
        assert!(copy.restore(&mut SnapshotReader::new(&builder.finish())).is_err());
        assert_eq!(copy.members().member("b").unwrap().id, 2);
        assert_eq!(value(copy.database().unwrap(), b"second"), 2);
    }
    copy.restore(&mut SnapshotReader::new(&saved)).unwrap();
    assert!(copy.members().id_removed(2));
    assert_eq!(snapshot(copy.freeze(), 1), saved);
    let mut foreign = Replica::default();
    let other = Command::Init { db: [2; 16], name: "extra".into(), host: "a".into(), member: 7 };
    assert_eq!(apply(&mut foreign, 2, &other), Answer::Member(7));
    assert!(foreign.restore(&mut SnapshotReader::new(&saved)).is_err());
    assert!(matches!(apply(&mut foreign, 3, &cmd), Answer::Txn(reply)
        if decode_commit(&reply) == Some(Err(Error::Foreign))));
    assert_eq!(foreign.database().unwrap().keys(), 0);
    Ok(())
}

pub const SCENARIOS: &[(&str, fn() -> Result<(), String>)] = &[
    ("rdb_atomic", atomic),
    ("rdb_isolation", isolation),
    ("rdb_watch", watch),
    ("rdb_placements", placements),
    ("rdb_leases", leases),
    ("rdb_retention", retention),
    ("rdb_pages", pages),
    ("rdb_quota", quota),
    ("rdb_replicated", replicated),
    ("rdb_snapshot_catchup", snapshot_catchup),
    ("rdb_restart", restart),
    ("rdb_instance_snapshot", instance_snapshot),
];

#[derive(Clone, Debug)]
struct ModelRow {
    v: u64,
    created: u64,
    modified: u64,
    version: u64,
}

fn check_map(s: &State, model: &BTreeMap<Vec<u8>, ModelRow>, revision: u64) {
    assert_eq!(s.keys(), model.len());
    assert_eq!(s.revision(), revision);
    let mut after = Vec::new();
    let mut wanted = model.iter();
    loop {
        let page = read(s, list(b"", &after, revision, 27)).unwrap();
        assert_eq!(page.revision, revision);
        for row in page.entries {
            let (key, want) = wanted.next().expect("extra key");
            assert_eq!(row.key.as_ref(), key);
            assert_eq!(row.value.as_ref(), want.v.to_le_bytes());
            assert_eq!((row.created, row.modified, row.version), (want.created, want.modified, want.version));
            after = key.clone();
        }
        if !page.more { break; }
    }
    assert!(wanted.next().is_none());
}

/// Independent copy-and-discard model. In particular use i128 arithmetic
/// for bounded counters and a flat map instead of the paged implementation.
pub fn run(seed: u64, steps: u64) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut s = empty();
    let mut model: BTreeMap<Vec<u8>, ModelRow> = BTreeMap::new();
    let mut revision = 0;
    for i in 1..=steps {
        let key = (rng.below(180) as u16).to_be_bytes().to_vec();
        let other = vec![255, rng.below(80) as u8];
        let current = model.get(&key);
        let observed = current.map_or(0, |row| row.modified);
        let expected = if rng.chance(80) { observed } else { i };
        let matched = observed == expected;
        let delta = rng.below(17) as i64 - 8;
        let fresh = rng.below(101);
        let first = if rng.chance(30) { Mutation::Delete(key.clone()) } else { put(&key, fresh) };
        let second = if rng.chance(50) { put(&other, fresh) }
                     else { Mutation::Add { key: other.clone(), delta, min: 0, max: 100 } };
        let t = Transaction {
            db: DB,
            compare: vec![Compare::Modified(key.clone(), expected)],
            success: vec![first, second],
            failure: vec![Mutation::Delete(other.clone())],
        };
        let mut copy = model.clone();
        let mut changed = 0;
        let mut aborted = false;
        for op in if matched { &t.success } else { &t.failure } {
            let (k, v) = match op {
                Mutation::Put(k, _) => (k, fresh),
                Mutation::Delete(k) => {
                    changed += u8::from(copy.remove(k).is_some());
                    continue;
                }
                Mutation::Add { key, .. } => {
                    let Some(v) = copy.get(key).map(|row| row.v as i128 + delta as i128)
                        .filter(|v| (0..=100).contains(v)) else {
                        aborted = true;
                        break;
                    };
                    (key, v as u64)
                }
            };
            let old = model.get(k);
            if old.is_some_and(|row| row.v == v) { continue; }
            changed += 1;
            copy.insert(k.clone(), ModelRow { v, created: old.map_or(i, |e| e.created), modified: i,
                                              version: old.map_or(1, |e| e.version + 1) });
        }
        let before = revision;
        let mut events = BTreeMap::new();
        if !aborted {
            for k in [&key, &other] {
                if model.get(k).map(|row| row.v) != copy.get(k).map(|row| row.v) {
                    events.insert(k.clone(), !copy.contains_key(k));
                }
            }
        }
        let got = apply(&mut s, i, &t);
        if aborted {
            assert_eq!(got, Err(Error::Counter));
        } else {
            if changed != 0 { revision = i; }
            assert_eq!(got, Ok(Commit { matched, changed, revision }));
            model = copy;
        }
        let page = s.watch(b"", before).unwrap();
        assert_eq!(page.revision, revision);
        assert!(!page.more);
        assert_eq!(page.batches.len(), usize::from(!events.is_empty()));
        for b in page.batches {
            assert_eq!(b.revision, i);
            assert_eq!(b.changes.len(), events.len());
            assert_eq!(b.changes.into_iter().map(|e| (e.key.to_vec(), e.deleted))
                       .collect::<BTreeMap<_, _>>(), events);
        }
        if rng.chance(10) {
            let mut bytes = t.encode().unwrap();
            let at = rng.below(bytes.len() as u64) as usize;
            bytes[at] ^= 1 << rng.below(8);
            if let Some(other) = Transaction::decode(&bytes) {
                assert_eq!(other.encode(), Some(bytes));
            } else {
                assert_eq!(decode_commit(&s.apply(i + 1, &bytes)), Some(Err(Error::Invalid)));
            }
        }
        if rng.chance(3) {
            let snap = snapshot(s.freeze(), rng.range(1, 400) as usize);
            let mut restored = empty();
            restored.restore(&mut SnapshotReader::new(&snap)).unwrap();
            s = restored;
        }
        if i % 23 == 0 || i == steps || aborted { check_map(&s, &model, revision); }
    }
    Ok(())
}


/// Opt-in release-mode load test. One sample covers encoding, application
/// and decoding a reply. Avoid keeping more than 50k timings in any block.
pub fn load() -> Result<(), String> {
    use std::time::Instant;
    fn report(name: &str, mut ns: Vec<u64>, seconds: f64) {
        ns.sort_unstable();
        let pct = |p: usize| ns[(p * ns.len()).div_ceil(100) - 1] as f64 / 1000.0;
        println!("{name:21} {:>7} ops  {:>10.0} ops/s  p50 {:>8.3} us  p95 {:>8.3} us  p99 {:>8.3} us",
                 ns.len(), ns.len() as f64 / seconds, pct(50), pct(95), pct(99));
    }
    fn bench(name: &str, n: u64, mut op: impl FnMut(u64)) {
        let mut ns = Vec::with_capacity(n as usize);
        let begin = Instant::now();
        for i in 1..=n {
            let at = Instant::now();
            op(i);
            ns.push(at.elapsed().as_nanos() as u64);
        }
        report(name, ns, begin.elapsed().as_secs_f64());
    }
    let mut s = empty();
    let mut idx = 0;
    let key = |n: u64| n.to_be_bytes().to_vec();
    let write = |n, v| transaction(vec![Mutation::Put(key(n), vec![v; 128])]).encode().unwrap();
    let mut rng = Rng::new(73);
    for keys in [1_000u64, 10_000, 50_000] {
        for n in s.keys() as u64..keys {
            idx += 1;
            assert_eq!(decode_commit(&s.apply(idx, &write(n, 0))).unwrap().unwrap().changed, 1);
        }
        println!("{} keys, {} encoded snapshot bytes", keys, s.size());
        bench("get", 50_000, |_| {
            let q = Query::Get { db: DB, key: key(rng.below(keys)) }.encode().unwrap();
            let p = decode_page(&s.query(&q)).unwrap().unwrap();
            assert_eq!(p.entries.len(), 1);
        });
        bench("put", 50_000, |i| {
            idx += 1;
            let w = write(rng.below(keys), (i % 251) as u8);
            decode_commit(&s.apply(idx, &w)).unwrap().unwrap();
        });
        let f = s.freeze();
        let revision = s.revision();
        bench("put with pinned root", 50_000, |i| {
            idx += 1;
            let w = write(rng.below(keys), (i % 251) as u8);
            decode_commit(&s.apply(idx, &w)).unwrap().unwrap();
        });
        let at = Instant::now();
        let data = snapshot(f, 32768);
        let save = at.elapsed();
        let mut restored = empty();
        let at = Instant::now();
        restored.restore(&mut SnapshotReader::new(&data)).unwrap();
        println!("freeze stream {:.2} ms, restore {:.2} ms", save.as_secs_f64() * 1000.0, at.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(restored.revision(), revision);
        assert_eq!(snapshot(restored.freeze(), 7777), data);
    }
    let init = transaction(vec![put(b"cpu", 500_000), put(b"ram", 1_000_000)]);
    idx += 1;
    apply(&mut s, idx, &init).unwrap();
    bench("four-key claim", 50_000, |i| {
        let mut t = transaction(vec![add(b"cpu", -8), add(b"ram", -16), put(b"owner", i), put(b"operation", i)]);
        t.compare.push(Compare::Revision(s.revision()));
        idx += 1;
        assert_eq!(decode_commit(&s.apply(idx, &t.encode().unwrap())).unwrap().unwrap().changed, 4);
    });
    assert_eq!((value(&s, b"cpu"), value(&s, b"ram")), (100_000, 200_000));

    // Eight clients deliberately race on one revision, one winner per
    // round. A mutex serializes application, just as a single RSM does.
    let state = std::sync::Mutex::new((idx, s));
    let barrier = std::sync::Barrier::new(8);
    let at = Instant::now();
    let mut samples = Vec::with_capacity(40_000);
    let mut won = 0;
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8).map(|_| scope.spawn(|| {
            let mut timings = Vec::with_capacity(5000);
            let mut wins = 0;
            for _ in 0..5000 {
                let mut t = transaction(vec![add(b"cpu", -1)]);
                t.compare.push(Compare::Revision(state.lock().unwrap().1.revision()));
                barrier.wait();
                let start = Instant::now();
                let bytes = t.encode().unwrap();
                {
                    let mut guard = state.lock().unwrap();
                    let (at, s) = &mut *guard;
                    *at += 1;
                    wins += usize::from(decode_commit(&s.apply(*at, &bytes)).unwrap().unwrap().matched);
                }
                timings.push(start.elapsed().as_nanos() as u64);
                barrier.wait();
            }
            (timings, wins)
        })).collect();
        for worker in workers {
            let (times, n) = worker.join().unwrap();
            samples.extend(times);
            won += n;
        }
    });
    report("8 clients, attempts", samples, at.elapsed().as_secs_f64());
    assert_eq!(won, 5000);
    assert_eq!(value(&state.lock().unwrap().1, b"cpu"), 95_000);
    println!("{} accepted, {} conflicts", won, 40_000 - won);

    let (mut ms, client) = group(&[1, 2, 3]);
    bench("three voters", 20_000, |seq| {
        let w = write(seq % 1024, (seq % 251) as u8);
        ms[0].submit(client, seq, &w).unwrap();
        let events = settle(&mut ms, None);
        assert!(events.iter().any(|(i, e)| *i == 0 && matches!(e, Event::Applied { seq: n, answer, .. }
            if *n == seq && decode_commit(answer).unwrap().unwrap().changed == 1)));
    });
    let head = snapshot(ms[0].state().freeze(), 4096);
    for m in &ms[1..] { assert_eq!(head, snapshot(m.state().freeze(), 8192)); }
    println!("all voters converged, leader snapshots {}", ms[0].stats().snapshots);
    Ok(())
}

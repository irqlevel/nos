//! Atomic capacity accounting for durable placements. The request names
//! allocatable totals. A new sample never resets an outstanding debit.
use alloc::{format, vec, vec::Vec};
use crate::{Compare, Mutation, State, Transaction};

#[derive(Clone, Copy)]
pub struct Resources {
    pub cpus: u64,
    pub mib: u64,
}

pub fn budget(host: &str) -> Vec<u8> { format!("capacity/{}", host).into_bytes() }

pub fn used(state: &State, host: &str) -> Option<Resources> {
    let Some(e) = state.get(&budget(host)) else { return Some(Resources { cpus: 0, mib: 0 }); };
    if e.value.len() != 16 { return None; }
    Some(Resources {
        cpus: u64::from_le_bytes(e.value[..8].try_into().ok()?),
        mib: u64::from_le_bytes(e.value[8..].try_into().ok()?),
    })
}

pub fn change(state: &State, name: &str, uuid: &str, expected: u64, next: Option<&[u8]>)
    -> Transaction
{
    let key = format!("resources/vm/{}", name).into_bytes();
    let index = format!("owners/{}", uuid).into_bytes();
    let mut compare = vec![Compare::Modified(key.clone(), expected)];
    let mut success = Vec::new();
    if expected == 0 {
        compare.push(Compare::Modified(index.clone(), 0));
        compare.push(Compare::Modified(format!("reservations/vm/{}", name).into_bytes(), 0));
        success.push(Mutation::Put(index, name.as_bytes().to_vec()));
    } else {
        compare.push(Compare::Value(index.clone(), name.as_bytes().to_vec()));
        if next.is_none() {
            success.push(Mutation::Delete(index));
            success.push(Mutation::Delete(format!("attempts/{}", name).into_bytes()));
        }
    }
    success.push(match next {
        Some(doc) => Mutation::Put(key, doc.to_vec()),
        None => Mutation::Delete(key),
    });
    Transaction { db: state.id(), compare, success, failure: Vec::new() }
}

/// Reserve the full amount on every allowed host, including a hot spare.
/// The same transaction releases the exact previous claim on detach.
pub fn account(state: &State, tx: &mut Transaction, host: &str, request: Resources, limit: Option<Resources>)
    -> Option<()>
{
    let key = budget(host);
    let used = used(state, host)?;
    let (cpu, ram) = match limit {
        Some(cap) => {
            tx.compare.push(Compare::Modified(format!("reservations/node/{}", host).into_bytes(), 0));
            (used.cpus.checked_add(request.cpus).filter(|n| *n <= cap.cpus)?,
             used.mib.checked_add(request.mib).filter(|n| *n <= cap.mib)?)
        }
        None => (used.cpus.checked_sub(request.cpus)?, used.mib.checked_sub(request.mib)?),
    };
    tx.compare.push(Compare::Modified(key.clone(), state.get(&key).map_or(0, |e| e.modified)));
    if cpu == 0 && ram == 0 {
        tx.success.push(Mutation::Delete(key));
    } else {
        let mut bytes = cpu.to_le_bytes().to_vec();
        bytes.extend_from_slice(&ram.to_le_bytes());
        tx.success.push(Mutation::Put(key, bytes));
    }
    Some(())
}

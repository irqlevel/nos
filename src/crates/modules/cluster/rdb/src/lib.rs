//! Independent, explicitly provisioned RDB instances over ipcnet.
//! One `db=NAME` per slot. With no parameters the single slot is control.
//! Loading never creates a group or reinitializes a missing log.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod maintenance;
mod provider;

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::fmt::Write;
use kcore::{cmd::Output, error::Error, ipc::Message, mgmt::Provider};
use raftmember::offered::{self, Group, Half, MemberFile, Offered, Starter};
use raftmember::{App, Core, Log};
use rdb::replica::{Answer, Command, Replica};

const ROOT: &str = "/etc/rdb";
const NONE: &str = "no serving member for this database";
const MAX_LOCAL: usize = 8;
const NAME_MAX: usize = 32;

struct Database {
    name: String,
    group: Offered<Server>,
}

struct Server {
    half: Half,
    address: String,
    maintenance: maintenance::Maintenance,
}

impl Starter<Server> for Database {
    fn offered(&self) -> &Offered<Server> { &self.group }

    fn start(&self, me: MemberFile, log: Option<Log>, fresh: bool, campaign: bool) -> Result<(), String> {
        if self.group.runner.running() || self.name != me.name || me.group == [0; 16] {
            return Err(String::from("member already running or wrong database identity"));
        }
        let log = match log {
            Some(log) => log,
            None => raftmember::open_log(&self.group.dir, me.id, fresh, "recover from another RDB member")?,
        };
        let rsm = raftmember::member_rsm::<Replica>(log, me.id, fresh || campaign, None)?;
        if rsm.state().members().group().is_some_and(|g| g.id != me.group || g.name != me.name) {
            return Err(String::from("log belongs to a different RDB instance"));
        }
        let id = me.id;
        let server = Server { maintenance: maintenance::Maintenance::default(),
                              address: Server::mailbox(Some(&me.name)), half: Half { me, lost: self.group.lost.clone() } };
        self.group.runner.spawn(Server::TASK, raftmember::Member::new(server, rsm, id)?)
    }
}

impl App for Server {
    type State = Replica;
    type Command = Command;
    type Answer = Answer;
    type Waiter = ();

    const NAME: &'static str = "rdb";
    const LOG: &'static str = "rdb";
    const TRACED_AS: kcore::trace::RaftOf = kcore::trace::RaftOf::Rdb;

    fn address(&self) -> &str { &self.address }
    fn encode_command(cmd: &Command) -> Vec<u8> { cmd.encode() }
    fn decode_command(bytes: &[u8]) -> Option<Command> { Command::decode(bytes) }
    fn encode_answer(answer: &Answer) -> Vec<u8> { answer.encode() }
    fn decode_answer(bytes: &[u8]) -> Option<Answer> { Answer::decode(bytes) }

    fn group(&self, _core: &Core<Self>) -> Option<rdb::Id> { Some(self.half.me.group) }
    fn node_of(&self, core: &Core<Self>, name: &str) -> Option<u64> { self.half.node_of(core, name) }
    fn host_of(&self, core: &Core<Self>, node: u64) -> Option<String> { self.half.host_of(core, node) }
    fn wanted(&self, core: &Core<Self>) -> (Vec<u64>, Vec<u64>) { self.half.wanted(core) }

    fn on_message(&mut self, core: &mut Core<Self>, m: &Message) {
        if !self.half.on_message(&*self, core, m) { core.note_refused(); }
    }

    fn turn(&mut self, core: &mut Core<Self>) {
        self.half.turn(core);
        if core.role() != raft::Role::Leader { return; }
        let Some(state) = core.state().database() else { return };
        let now = kcore::time::boot_time_ns() / 1_000_000;
        let term = core.rsm().node().term();
        if let Some(tx) = self.maintenance.poll(state, self.half.me.name == "control", term, now) {
            if let Some(bytes) = tx.encode() {
                core.ask(self, Command::Txn(bytes), raftmember::Pending::App(()));
            }
        }
    }

    fn before_submit(&mut self, core: &mut Core<Self>, cmd: &Command) -> Result<(), String> {
        if let Command::Retire { host, member } = cmd {
            if core.state().assigned(host) {
                return Err(String::from("release managed VMs on this member first"));
            }
            if *member == core.node() && *host == self.half.me.host {
                let staying = core.state().members().voters();
                let _ = core.hand_lead_on(&staying);
                return Err(String::from("RDB leader transfer requested, retry once the group elects a successor"));
            }
        }
        Ok(())
    }

    fn halt(&self, core: &Core<Self>) -> Option<String> {
        let roll = core.state().members();
        if roll.group().is_some_and(|g| g.id != self.half.me.group || g.name != self.half.me.name) {
            return Some(String::from("foreign RDB state"));
        }
        roll.id_removed(core.node()).then(|| String::from("this RDB member was retired"))
    }
}

impl Group for Server {
    const MODULE: &'static str = "rdb";
    const WHAT: &'static str = "database";
    const AN: &'static str = "a database";
    const KIND: &'static str = "database";
    const WORD: &'static str = "rdb";
    const MEMBER: &'static str = "database member";
    const DIR: &'static str = ROOT;
    const TASK: &'static str = "rdb/raft";
    const IDLE_TASK: &'static str = "rdb/idle";

    fn mailbox(slot: Option<&str>) -> String {
        alloc::format!("rdb.{}", slot.unwrap_or("control"))
    }

    fn members(s: &Replica) -> &members::Members { s.members() }

    fn init(db: rdb::Id, name: &str, host: &str, member: u64) -> Command {
        Command::Init { db, name: String::from(name), host: String::from(host), member }
    }

    fn add(host: &str, member: u64) -> Command { Command::Add { host: String::from(host), member } }

    // Only the guarded provider issues removal. Zero can never match a member.
    fn remove(host: &str) -> Command { Command::Retire { host: String::from(host), member: 0 } }

    fn done(answer: Answer) -> Result<u64, String> {
        match answer {
            Answer::Member(id) => Ok(id),
            _ => Err(String::from("RDB membership change refused")),
        }
    }
}

struct Module {
    service: Option<rdbclient::Service>,
    provider: Option<Provider>,
    slots: Vec<Arc<Database>>,
}

impl kmod::Module for Module {}

impl Drop for Module {
    fn drop(&mut self) {
        drop(self.service.take());
        drop(self.provider.take());
        for db in &self.slots { db.group.shut(); }
    }
}

fn init(params: &kmod::Params, out: &mut Output) -> kcore::error::Result<Box<dyn kmod::Module>> {
    let mut names = Vec::new();
    for (key, value) in params.words() {
        let ("db", Some(name)) = (key, value) else { return Err(Error::InvalidValue) };
        if !members::valid_name(name) || name.len() > NAME_MAX || names.len() >= MAX_LOCAL || names.contains(&name) {
            return Err(Error::InvalidValue);
        }
        names.push(name);
    }
    if names.is_empty() { names.push("control"); }
    let mut module = Module { service: None, provider: None, slots: Vec::new() };
    for name in names {
        let dir = alloc::format!("{}/{}", ROOT, name);
        let group = Offered::at(&dir, Some(String::from(name))).ok_or(Error::NoMemory)?;
        let db = Arc::new(Database { name: String::from(name), group });
        module.slots.push(db.clone());
        if raftmember::snapshot_limit() < rdb::replica::SNAPSHOT_REQUIRED {
            db.group.runner.hold("insufficient snapshot budget for RDB");
            let _ = writeln!(out, "rdb {}: need {} bytes per snapshot, available {}", name,
                             rdb::replica::SNAPSHOT_REQUIRED, raftmember::snapshot_limit());
            continue;
        }
        if let Err(why) = offered::load(&db) {
            let _ = writeln!(out, "rdb {}: {}", name, why);
        }
    }
    module.provider = Some(provider::register(module.slots.clone()).map_err(|why| {
        let _ = writeln!(out, "rdb: {}", why.name());
        Error::InvalidValue
    })?);
    module.service = Some(rdbclient::serve()?);
    Ok(Box::new(module))
}

kmod::module!(name: "rdb", init_with_params: init);

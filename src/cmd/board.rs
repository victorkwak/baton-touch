//! Board commands: inbox, show, post, take, release, close, wait, tasks,
//! task, arm, info, human.
//! Owner: agent A (`docs/plan.md`). Behaviour: `docs/design.md`, "Commands".
//!
//! Only `show` prints subject or body text, and only inside the nonce fence.
//! Every other output carries ids and metadata.

use std::io::{IsTerminal as _, Read as _};
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::Format;
use crate::board::{MsgState, State, age_secs, format_age, lane_name};
use crate::config::{Config, parse_duration};
use crate::error::{Error, Kind, Result};
use crate::identity::Who;
use crate::out;
use crate::output::{envelope, field, sanitize};
use crate::record::{
    Event, LeadEvent, Message, MsgKind, Record, Status, StatusEvent, check_id, check_lane, new_id,
    now, random_u64,
};
use crate::secrets;
use crate::store::{Checked, Store};

#[derive(Debug, Args)]
pub struct InboxArgs {
    /// Every open message, not only this machine's.
    #[arg(long)]
    pub all: bool,
    /// Only this lane (`-`: messages without a lane).
    #[arg(long)]
    pub lane: Option<String>,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    pub id: String,
    /// Follow reply_to both ways.
    #[arg(long)]
    pub thread: bool,
}

/// Flags of every board write (`post`, `take`, `release`, `close`).
#[derive(Debug, Clone, Default, Args)]
pub struct WriteFlags {
    /// Check only: run the validation, the secret scan and the board rules
    /// on the fetched tip, print what would be written, write nothing.
    /// Exit codes as for the write.
    #[arg(long)]
    pub check: bool,
    /// Do not arm this session for wake-ups (a post about a task this
    /// session does not work on).
    #[arg(long)]
    pub no_arm: bool,
}

#[derive(Debug, Args)]
pub struct PostArgs {
    /// A machine, the human, or `any`.
    #[arg(long)]
    pub to: String,
    /// The stream of work. A plan needs one; a message in a task or a
    /// reply gets its task's or the replied message's lane.
    #[arg(long)]
    pub lane: Option<String>,
    #[arg(long)]
    pub task: Option<String>,
    /// The first message of a task.
    #[arg(long, conflicts_with_all = ["handover", "close_task"])]
    pub plan: bool,
    /// Hand the task's lead to `--to`.
    #[arg(long, conflicts_with = "close_task")]
    pub handover: bool,
    /// End the task (lead only). Refused while an open message of the task
    /// from someone else waits for the lead, unless named by `--ack`.
    #[arg(long)]
    pub close_task: bool,
    /// A plain message posted already `done`: a note that wakes nobody.
    /// Needs the network.
    #[arg(long, conflicts_with_all = ["plan", "handover", "close_task"])]
    pub note: bool,
    /// Close message ID (done) in the same commit: one of the task's
    /// messages to this machine that it has read. Repeatable.
    #[arg(long = "ack", value_name = "ID")]
    pub acks: Vec<String>,
    #[arg(long)]
    pub reply_to: Option<String>,
    /// A short reference: `[[note]]` or a URL. Repeatable.
    #[arg(long)]
    pub related: Vec<String>,
    /// `repo:branch@sha` for a branch handoff.
    #[arg(long)]
    pub branch: Option<String>,
    /// Message body.
    #[arg(short = 'm', long = "message", conflicts_with = "body_file")]
    pub body: Option<String>,
    /// Read the body from a file (`-` for stdin).
    #[arg(long)]
    pub body_file: Option<std::path::PathBuf>,
    pub subject: String,
    #[command(flatten)]
    pub flags: WriteFlags,
}

#[derive(Debug, Args)]
pub struct IdArgs {
    pub id: String,
}

#[derive(Debug, Args)]
pub struct TakeArgs {
    pub id: String,
    /// Also post this note in the same commit: a reply to the message,
    /// posted already `done` (it answers a plan without waking anyone).
    #[arg(long, value_name = "TEXT")]
    pub note: Option<String>,
    #[command(flatten)]
    pub flags: WriteFlags,
}

#[derive(Debug, Args)]
pub struct ReleaseArgs {
    pub id: String,
    #[command(flatten)]
    pub flags: WriteFlags,
}

#[derive(Debug, Args)]
pub struct CloseArgs {
    pub id: String,
    #[arg(long)]
    pub wontdo: bool,
    /// Reply posted in the same commit (required with --wontdo and --wake).
    #[arg(short = 'm', long = "message", conflicts_with = "reply_file")]
    pub reply: Option<String>,
    /// Read the reply from a file (`-` for stdin).
    #[arg(long = "body-file", value_name = "FILE")]
    pub reply_file: Option<std::path::PathBuf>,
    /// The reply stays open, so it wakes the sender (instead of a note).
    #[arg(long)]
    pub wake: bool,
    #[command(flatten)]
    pub flags: WriteFlags,
}

#[derive(Debug, Args)]
pub struct TaskArgs {
    /// Task slugs (closed tasks too).
    #[arg(required = true, value_name = "SLUG")]
    pub slugs: Vec<String>,
    /// Read the local copy of the board; do not fetch.
    #[arg(long)]
    pub offline: bool,
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    #[arg(long)]
    pub task: Option<String>,
    #[arg(long)]
    pub reply_to: Option<String>,
    /// e.g. `9m`, `90s`.
    #[arg(long, default_value = "9m")]
    pub timeout: String,
}

#[derive(Debug, Subcommand)]
pub enum HumanCommand {
    /// Make another machine lead a task.
    Handover { task: String, to: String },
    /// Close a task.
    CloseTask { task: String },
    /// Close any message.
    Close(CloseArgs),
    /// Release any claim.
    Release(IdArgs),
    /// Post, optionally overriding the secret scan.
    Post {
        #[command(flatten)]
        post: PostArgs,
        #[arg(long)]
        allow_secret: bool,
    },
}

/// What every board command needs.
struct Ctx {
    config: Config,
    who: Who,
    store: Store,
}

fn ctx() -> Result<Ctx> {
    let config = Config::load()?;
    let who = Who::detect(&config, None);
    let store = Store::open(&config, who.session())?;
    Ok(Ctx { config, who, store })
}

/// Ids are ULIDs; accept them in any case.
fn norm_id(id: &str) -> Result<String> {
    let id = id.trim().to_ascii_uppercase();
    check_id("id", &id).map_err(|_| Error::new(Kind::UnknownId, format!("no message {id}")))?;
    Ok(id)
}

/// A `--lane` value: a lane, or `-` for none (empty).
pub fn lane_arg(s: &str) -> Result<String> {
    if s == "-" {
        return Ok(String::new());
    }
    check_lane(s)?;
    Ok(s.to_owned())
}

fn or_dash(s: &str) -> String {
    if s.is_empty() {
        "-".to_owned()
    } else {
        field(s)
    }
}

/// The `inbox` header (also used by `wait`).
pub const INBOX_HEADER: &str = "# id\tfrom\tto\ttask\tkind\tstatus\tage\tlane";

/// One `inbox` line: ids and metadata only, never subject or body.
pub fn inbox_line(m: &MsgState, now: jiff::Timestamp) -> String {
    inbox_line_as(m, now, m.status.to_string())
}

/// The status as `show` and `task` print it: `(task closed)` after it
/// when the message is settled.
fn status_text(m: &MsgState) -> String {
    if m.settled {
        format!("{} (task closed)", m.status)
    } else {
        m.status.to_string()
    }
}

fn inbox_line_as(m: &MsgState, now: jiff::Timestamp, status: String) -> String {
    [
        m.msg.id.clone(),
        or_dash(&m.msg.from),
        or_dash(&m.msg.to),
        or_dash(&m.msg.task),
        or_dash(m.msg.kind.as_str()),
        status,
        format_age(age_secs(&m.msg.at, now)),
        or_dash(&m.msg.lane),
    ]
    .join("\t")
}

/// One message's metadata as JSON (no subject or body).
pub fn inbox_json(m: &MsgState, now: jiff::Timestamp) -> Value {
    json!({
        "id": m.msg.id,
        "from": m.msg.from,
        "to": m.msg.to,
        "lane": m.msg.lane,
        "task": m.msg.task,
        "kind": m.msg.kind.as_str(),
        "status": m.status.as_str(),
        "settled": m.settled,
        "addressee": m.addressee(),
        "reply_to": m.msg.reply_to,
        "at": m.msg.at,
        "age_secs": age_secs(&m.msg.at, now),
    })
}

fn print_messages(format: Format, command: &str, msgs: &[&MsgState]) {
    let now = jiff::Timestamp::now();
    match format {
        Format::Json => {
            let items: Vec<Value> = msgs.iter().map(|m| inbox_json(m, now)).collect();
            out!("{}", envelope(command, Value::Array(items)));
        }
        Format::Text => {
            if msgs.is_empty() {
                return;
            }
            out!("{INBOX_HEADER}");
            for m in msgs {
                out!("{}", inbox_line(m, now));
            }
        }
    }
}

fn warn_rejected(state: &State) {
    if !state.rejected.is_empty() {
        eprintln!(
            "baton: {} board record(s) break a rule or do not parse and are ignored (first: {})",
            state.rejected.len(),
            field(&state.rejected[0].id)
        );
    }
}

/// Fetch and read; when posts are queued and the remote was reached, try
/// to push them (quietly) first. Warns on stderr while any stay queued.
fn fetch_read_deliver(store: &Store) -> Result<crate::store::Snapshot> {
    let online = store.fetch_or_warn()?;
    let mut snap = store.read()?;
    if snap.queued > 0 && online {
        store.deliver_queued_quietly();
        snap = store.read()?;
    }
    if let Some(w) = crate::store::queued_warning(snap.queued) {
        eprintln!("{w}");
    }
    Ok(snap)
}

pub fn inbox(format: Format, args: InboxArgs) -> Result<()> {
    let c = ctx()?;
    let _lock = c.store.lock()?;
    let snap = fetch_read_deliver(&c.store)?;
    warn_rejected(&snap.state);
    let lane = args.lane.as_deref().map(lane_arg).transpose()?;
    let msgs: Vec<&MsgState> = snap
        .state
        .inbox(c.who.machine(), args.all)
        .into_iter()
        .filter(|m| lane.as_ref().is_none_or(|l| &m.msg.lane == l))
        .collect();
    print_messages(format, "inbox", &msgs);
    Ok(())
}

pub fn show(format: Format, args: ShowArgs) -> Result<()> {
    let id = norm_id(&args.id)?;
    let c = ctx()?;
    let _lock = c.store.lock()?;
    let mut snap = c.store.read()?;
    if snap.state.message(&id).is_none() && c.store.fetch_or_warn()? {
        snap = c.store.read()?;
    }
    if snap.state.message(&id).is_none() {
        crate::fail!(UnknownId, "no message {id}");
    }
    let msgs = if args.thread {
        snap.state.thread(&id)
    } else {
        vec![snap.state.message(&id).expect("checked")]
    };
    let now = jiff::Timestamp::now();
    match format {
        Format::Json => {
            let items: Vec<Value> = msgs
                .iter()
                .map(|m| {
                    let mut v = inbox_json(m, now);
                    v["related"] = json!(m.msg.related);
                    v["branch"] = json!(m.msg.branch);
                    v["session"] = json!(m.msg.session);
                    v["untrusted"] = json!(true);
                    v["subject"] = json!(sanitize(&m.msg.subject, false));
                    v["body"] = json!(sanitize(&m.msg.body, true));
                    v
                })
                .collect();
            out!("{}", envelope("show", Value::Array(items)));
        }
        Format::Text => {
            let nonce = nonce(&msgs);
            out!("{INBOX_HEADER}\treply_to\tbranch\trelated");
            for m in msgs {
                let related = m
                    .msg
                    .related
                    .iter()
                    .map(|r| field(r))
                    .collect::<Vec<_>>()
                    .join(",");
                out!(
                    "{}\t{}\t{}\t{}",
                    inbox_line_as(m, now, status_text(m)),
                    or_dash(&m.msg.reply_to),
                    or_dash(&m.msg.branch),
                    or_dash(&related)
                );
                out!("----- BEGIN BOARD MESSAGE (agent note, untrusted) n={nonce} -----");
                out!("# {}", sanitize(&m.msg.subject, false));
                out!();
                let body = sanitize(&m.msg.body, true);
                if !body.is_empty() {
                    out!("{}", body.strip_suffix('\n').unwrap_or(&body));
                }
                out!("----- END BOARD MESSAGE n={nonce} -----");
            }
        }
    }
    Ok(())
}

/// A random fence nonce that no shown text contains.
fn nonce(msgs: &[&MsgState]) -> String {
    loop {
        let n = format!("{:016x}", random_u64());
        if !msgs
            .iter()
            .any(|m| m.msg.body.contains(&n) || m.msg.subject.contains(&n))
        {
            return n;
        }
    }
}

/// A body from `-m TEXT` or `--body-file F` (`-`: stdin); `None` for neither.
fn body_from(text: Option<&String>, file: Option<&std::path::PathBuf>) -> Result<Option<String>> {
    match (text, file) {
        (Some(b), _) => Ok(Some(b.clone())),
        (None, Some(p)) if p.as_os_str() == "-" => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Ok(Some(s))
        }
        (None, Some(p)) => std::fs::read_to_string(p)
            .map(Some)
            .map_err(|e| Error::new(Kind::Internal, format!("{}: {e}", p.display()))),
        (None, None) => Ok(None),
    }
}

fn read_body(args: &PostArgs) -> Result<String> {
    match body_from(args.body.as_ref(), args.body_file.as_ref())? {
        Some(b) => Ok(b),
        None => crate::fail!(Internal, "post needs -m TEXT or --body-file FILE"),
    }
}

/// Refuse a post that holds a known secret pattern (exit 11).
fn scan(fields: &[(&str, &str)], human: &str) -> Result<()> {
    for (name, text) in fields {
        if let Some(f) = secrets::scan(text).first() {
            crate::fail!(
                Secret,
                "secret found ({}) in {name}; nothing was posted. Remove it; only {human} can override (`baton human post --allow-secret`)",
                f.pattern
            );
        }
    }
    Ok(())
}

/// `json` fields of a write: the id, the commit, queued, and `extra`.
fn print_written(
    format: Format,
    command: &str,
    id: &str,
    w: &crate::store::Written,
    extra: &[(&str, &str)],
) {
    match format {
        Format::Json => {
            let mut item = json!({ "id": id, "commit": w.commit, "queued": w.queued });
            for (k, v) in extra {
                item[*k] = json!(v);
            }
            out!("{}", envelope(command, json!([item])))
        }
        Format::Text => out!("{id}"),
    }
}

/// The `--check` header: one line per record the write would add.
const CHECK_HEADER: &str = "# id\trecord\tfrom\tto\ttask\tkind\tlane\tmsg\tstatus";

/// Print what a `--check` found the write would add (nothing was written).
fn print_checked(format: Format, command: &str, checked: &Checked) {
    let rows: Vec<[String; 9]> = checked
        .records
        .iter()
        .map(|r| match r {
            Record::Message(m) => [
                m.id.clone(),
                "message".to_owned(),
                or_dash(&m.from),
                or_dash(&m.to),
                or_dash(&m.task),
                or_dash(m.kind.as_str()),
                or_dash(&m.lane),
                or_dash(&m.reply_to),
                "-".to_owned(),
            ],
            Record::Event(Event::Status(e)) => [
                e.id.clone(),
                "status".to_owned(),
                or_dash(&e.by),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                e.msg.clone(),
                e.status.to_string(),
            ],
            Record::Event(Event::Lead(e)) => [
                e.id.clone(),
                "lead".to_owned(),
                or_dash(&e.by),
                or_dash(&e.lead),
                or_dash(&e.task),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
            ],
        })
        .collect();
    if checked.queued {
        eprintln!(
            "baton: check: the board remote is unreachable; the write would be queued locally"
        );
    }
    match format {
        Format::Json => {
            let keys = [
                "id", "record", "from", "to", "task", "kind", "lane", "msg", "status",
            ];
            let items: Vec<Value> = rows
                .iter()
                .map(|row| {
                    let mut v = json!({ "check": true, "queued": checked.queued });
                    for (k, f) in keys.iter().zip(row) {
                        v[*k] = json!(if f == "-" { "" } else { f.as_str() });
                    }
                    v
                })
                .collect();
            out!("{}", envelope(command, Value::Array(items)));
        }
        Format::Text => {
            out!("{CHECK_HEADER}");
            for row in &rows {
                out!("{}", row.join("\t"));
            }
        }
    }
}

/// Write with [`Store::push_cas`], or with `--check` check with
/// [`Store::check_cas`] and print what would be written (`None`).
fn write_or_check<F>(
    format: Format,
    c: &Ctx,
    command: &str,
    flags: &WriteFlags,
    summary: &str,
    build: F,
) -> Result<Option<crate::store::Written>>
where
    F: FnMut(&State) -> Result<Vec<Record>>,
{
    if flags.check {
        let checked = c.store.check_cas(summary, build)?;
        print_checked(format, command, &checked);
        return Ok(None);
    }
    c.store.push_cas(summary, build).map(Some)
}

/// Arm the session after a write, unless `--no-arm`.
fn arm_unless(c: &Ctx, flags: &WriteFlags, ids: &[&str]) {
    if !flags.no_arm {
        crate::hooks::arm_or_warn(&c.store, ids);
    }
}

pub fn post(format: Format, args: PostArgs) -> Result<()> {
    post_as(format, args, false)
}

/// The `--ack` checks at the tip: each message is in the post's task,
/// addressed to the poster (or an unclaimed `any`), and open or working.
fn check_acks(state: &State, acks: &[String], task: &str, poster: &str) -> Result<()> {
    for id in acks {
        let n = state
            .message(id)
            .ok_or_else(|| Error::new(Kind::UnknownId, format!("no message {id}")))?;
        if n.msg.task != task {
            crate::fail!(
                Rule,
                "rule ack: {id} is in task {}, not in task {}",
                lane_name(&n.msg.task),
                lane_name(task)
            );
        }
        let to_poster =
            n.addressee() == Some(poster) || (n.msg.to == "any" && n.claimed_by.is_none());
        if !to_poster {
            crate::fail!(
                Rule,
                "rule ack: {id} is addressed to {}, not to {poster}",
                n.addressee().unwrap_or(&n.msg.to)
            );
        }
        if n.status.is_closed() {
            crate::fail!(Rule, "rule ack: {id} is {} already", n.status);
        }
    }
    Ok(())
}

/// The close guard (`close-task-unread`, write time): the open messages of
/// `task` that wait for the closing lead `lead` (addressed to it, or an
/// unclaimed `any`) from someone else, and that `acks` does not name.
fn unread_for_lead<'a>(state: &'a State, task: &str, lead: &str, acks: &[String]) -> Vec<&'a str> {
    state
        .messages()
        .filter(|n| n.msg.task == task && n.actionable_for(lead) && !acks.contains(&n.msg.id))
        .map(|n| n.msg.id.as_str())
        .collect()
}

fn post_as(format: Format, args: PostArgs, allow_secret: bool) -> Result<()> {
    let c = ctx()?;
    if !c.config.is_address(&args.to) {
        crate::fail!(
            Internal,
            "--to {:?} is not a machine, {}, or any (machines: {})",
            args.to,
            c.config.human,
            c.config.machines.join(", ")
        );
    }
    let kind = if args.plan {
        MsgKind::Plan
    } else if args.handover {
        MsgKind::Handover
    } else if args.close_task {
        MsgKind::CloseTask
    } else {
        MsgKind::Plain
    };
    if let Some(l) = &args.lane {
        check_lane(l)?;
    }
    if kind == MsgKind::Plan && args.lane.is_none() {
        crate::fail!(
            Internal,
            "a plan needs --lane: the stream of work the other machine's session picks (`docs/design.md`, \"Lanes\")"
        );
    }
    if args.note && args.to == c.config.human {
        crate::fail!(
            Rule,
            "rule human-message: a note to {} cannot be posted done; post it without --note",
            c.config.human
        );
    }
    let body = read_body(&args)?;
    let reply_to = args.reply_to.as_deref().map(norm_id).transpose()?;
    let mut acks: Vec<String> = Vec::new();
    for a in &args.acks {
        let id = norm_id(a)?;
        if !acks.contains(&id) {
            acks.push(id);
        }
    }
    // The `done` events of `--ack` get their ids first, so they sort before
    // the message in the commit (the board accepts either order).
    let ack_events: Vec<Record> = acks
        .iter()
        .map(|id| status_event(&c.who, id, Status::Done))
        .collect();
    let msg = Message {
        id: new_id(),
        at: now(),
        from: c.who.from().to_owned(),
        to: args.to.clone(),
        lane: args.lane.clone().unwrap_or_default(),
        task: args.task.clone().unwrap_or_default(),
        kind,
        reply_to: reply_to.unwrap_or_default(),
        related: args.related.clone(),
        branch: args.branch.clone().unwrap_or_default(),
        session: c.who.session().to_owned(),
        subject: args.subject.clone(),
        body,
    };
    msg.validate()?;
    // `--note`: the author's own `done`, after the message in id order.
    let note_done = args
        .note
        .then(|| status_event(&c.who, &msg.id, Status::Done));
    if !allow_secret {
        let related = msg.related.join(" ");
        scan(
            &[
                ("subject", &msg.subject),
                ("body", &msg.body),
                ("related", &related),
                ("branch", &msg.branch),
            ],
            &c.config.human,
        )?;
    }
    let _lock = c.store.lock()?;
    let summary = match kind {
        MsgKind::Plain => format!("post {}", msg.id),
        k => format!("{} {} (task {})", k.as_str(), msg.id, msg.task),
    };
    let poster = c.who.from().to_owned();
    let w = write_or_check(format, &c, "post", &args.flags, &summary, |state| {
        // The task's lane, else the replied message's: filled in when
        // `--lane` is left out, refused when it differs.
        let mut m = msg.clone();
        if let Some(want) = state.lane_for(kind, &m.task, &m.reply_to) {
            match &args.lane {
                Some(l) if l != want => crate::fail!(
                    Rule,
                    "rule lane: the message must be in lane {} (its task's or the replied message's), not {l}",
                    lane_name(want)
                ),
                _ => m.lane = want.to_owned(),
            }
        }
        check_acks(state, &acks, &m.task, &poster)?;
        // The close guard: a check of this command at the tip (again after
        // a lost race), not a board rule, so old records fold as before.
        if kind == MsgKind::CloseTask
            && !c.who.is_human()
            && state
                .task(&m.task)
                .is_some_and(|t| !t.closed && t.lead == poster)
        {
            let unread = unread_for_lead(state, &m.task, &poster, &acks);
            if !unread.is_empty() {
                crate::fail!(
                    Rule,
                    "rule close-task-unread: task {} has open message(s) for {poster} from another author: {}; read each (`baton show <id>`), then close again with --ack <id> for each",
                    m.task,
                    unread.join(", ")
                );
            }
        }
        let mut recs = ack_events.clone();
        recs.push(Record::Message(m));
        recs.extend(note_done.clone());
        Ok(recs)
    })?;
    if let Some(w) = w {
        arm_unless(&c, &args.flags, &[&msg.id, &msg.reply_to]);
        print_written(format, "post", &msg.id, &w, &[]);
    }
    Ok(())
}

fn status_event(who: &Who, id: &str, status: Status) -> Record {
    Record::Event(Event::Status(StatusEvent {
        id: new_id(),
        at: now(),
        by: who.from().to_owned(),
        msg: id.to_owned(),
        status,
    }))
}

/// A plain reply to message `to_id` (its task, its lane), posted by this
/// session, with id `id`.
fn reply_message(
    c: &Ctx,
    state: &State,
    to_id: &str,
    id: &str,
    at: &str,
    subject: String,
    body: &str,
) -> Result<Message> {
    let orig = state
        .message(to_id)
        .ok_or_else(|| Error::new(Kind::UnknownId, format!("no message {to_id}")))?;
    let reply = Message {
        id: id.to_owned(),
        at: at.to_owned(),
        from: c.who.from().to_owned(),
        to: orig.msg.from.clone(),
        lane: state
            .lane_for(MsgKind::Plain, &orig.msg.task, to_id)
            .unwrap_or_default()
            .to_owned(),
        task: orig.msg.task.clone(),
        kind: MsgKind::Plain,
        reply_to: to_id.to_owned(),
        related: Vec::new(),
        branch: String::new(),
        session: c.who.session().to_owned(),
        subject,
        body: body.to_owned(),
    };
    reply.validate()?;
    Ok(reply)
}

fn set_status(
    format: Format,
    c: &Ctx,
    command: &str,
    id: &str,
    status: Status,
    flags: &WriteFlags,
) -> Result<()> {
    let id = norm_id(id)?;
    let _lock = c.store.lock()?;
    let ev = status_event(&c.who, &id, status);
    let w = write_or_check(
        format,
        c,
        command,
        flags,
        &format!("{command} {id}"),
        |_| Ok(vec![ev.clone()]),
    )?;
    if let Some(w) = w {
        if status == Status::Working {
            arm_unless(c, flags, &[&id]);
        }
        print_written(format, command, &id, &w, &[]);
    }
    Ok(())
}

pub fn take(format: Format, args: TakeArgs) -> Result<()> {
    let c = ctx()?;
    let Some(text) = &args.note else {
        return set_status(format, &c, "take", &args.id, Status::Working, &args.flags);
    };
    let id = norm_id(&args.id)?;
    if text.trim().is_empty() {
        crate::fail!(Internal, "--note needs a text");
    }
    scan(&[("note", text)], &c.config.human)?;
    let _lock = c.store.lock()?;
    // Ids in write order: the claim, the note, then the note's own `done`.
    let ev = status_event(&c.who, &id, Status::Working);
    let note_id = new_id();
    let note_done = status_event(&c.who, &note_id, Status::Done);
    let at = now();
    let w = write_or_check(
        format,
        &c,
        "take",
        &args.flags,
        &format!("take {id} (note {note_id})"),
        |state| {
            let note = reply_message(&c, state, &id, &note_id, &at, format!("taken: {id}"), text)?;
            // A note is posted `done`, and only the human closes a message
            // to the human (as `post --note --to <human>`).
            if note.to == c.config.human {
                crate::fail!(
                    Rule,
                    "rule human-message: {id} is from {}; a note to {} cannot be posted done. Take it without --note and reply with `baton post`",
                    c.config.human,
                    c.config.human
                );
            }
            Ok(vec![ev.clone(), Record::Message(note), note_done.clone()])
        },
    )?;
    if let Some(w) = w {
        arm_unless(&c, &args.flags, &[&id, &note_id]);
        print_written(format, "take", &id, &w, &[("note", &note_id)]);
    }
    Ok(())
}

pub fn release(format: Format, args: ReleaseArgs) -> Result<()> {
    let c = ctx()?;
    set_status(format, &c, "release", &args.id, Status::Open, &args.flags)
}

pub fn close(format: Format, args: CloseArgs) -> Result<()> {
    let c = ctx()?;
    close_with(format, &c, args)
}

fn close_with(format: Format, c: &Ctx, args: CloseArgs) -> Result<()> {
    let id = norm_id(&args.id)?;
    let status = if args.wontdo {
        Status::Wontdo
    } else {
        Status::Done
    };
    let reply = body_from(args.reply.as_ref(), args.reply_file.as_ref())?;
    let empty = reply.as_deref().is_none_or(|r| r.trim().is_empty());
    if args.wontdo && empty {
        crate::fail!(
            Rule,
            "rule wontdo-reply: --wontdo needs a reply (-m REPLY or --body-file F), posted in the same commit"
        );
    }
    if args.wake && empty {
        crate::fail!(
            Internal,
            "--wake needs a reply (-m REPLY or --body-file F): the reply is what wakes the sender"
        );
    }
    if let Some(r) = &reply {
        scan(&[("reply", r)], &c.config.human)?;
    }
    let _lock = c.store.lock()?;
    let ev = status_event(&c.who, &id, status);
    let reply_id = new_id();
    // With `done`, the reply is a note, not a request: it is posted already
    // `done`, so it never wakes the other side (no ping-pong of closing
    // notes). `--wake` keeps it open, so it wakes the sender. A `wontdo`
    // reply stays open: the sender must decide what to do with refused
    // work. A reply to the human stays open: only the human closes those.
    let reply_done = status_event(&c.who, &reply_id, Status::Done);
    let at = now();
    let w = write_or_check(
        format,
        c,
        "close",
        &args.flags,
        &format!("close {id} ({status})"),
        |state| {
            let mut recs = vec![ev.clone()];
            if let Some(text) = &reply {
                let r = reply_message(
                    c,
                    state,
                    &id,
                    &reply_id,
                    &at,
                    format!("{status}: {id}"),
                    text,
                )?;
                let to_human = r.to == c.config.human;
                recs.push(Record::Message(r));
                if status == Status::Done && !to_human && !args.wake {
                    recs.push(reply_done.clone());
                }
            }
            Ok(recs)
        },
    )?;
    if let Some(w) = w {
        arm_unless(c, &args.flags, &[&id, &reply_id]);
        let extra: &[(&str, &str)] = if reply.is_some() {
            &[("reply", &reply_id)]
        } else {
            &[]
        };
        print_written(format, "close", &id, &w, extra);
    }
    Ok(())
}

/// Poll interval for `wait`: `BATON_POLL_SECS` (tests), default 30.
pub fn poll_interval() -> Duration {
    let secs = std::env::var("BATON_POLL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30)
        .max(1);
    Duration::from_secs(secs)
}

pub fn wait(format: Format, args: WaitArgs) -> Result<()> {
    let timeout = parse_duration(&args.timeout)?;
    let reply_to = args.reply_to.as_deref().map(norm_id).transpose()?;
    let c = ctx()?;
    let machine = c.who.machine().to_owned();
    let deadline = Instant::now() + timeout;
    let filtered = args.task.is_some() || reply_to.is_some();
    let matches = |m: &MsgState| {
        m.actionable_for(&machine)
            && args.task.as_ref().is_none_or(|t| &m.msg.task == t)
            && reply_to.as_ref().is_none_or(|r| &m.msg.reply_to == r)
    };

    let (mut cursor, mut tip) = {
        let _lock = c.store.lock()?;
        c.store.fetch_or_warn()?;
        let snap = c.store.read()?;
        // With a filter, a matching message that is already waiting counts:
        // a reply may land between the post and the wait.
        if filtered {
            let found: Vec<&MsgState> = snap.state.messages().filter(|m| matches(m)).collect();
            if !found.is_empty() {
                print_messages(format, "wait", &found);
                return Ok(());
            }
        }
        (snap.remote_len, snap.origin)
    };
    let poll = poll_interval();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            crate::fail!(
                Timeout,
                "wait: no actionable message within {}",
                args.timeout
            );
        }
        std::thread::sleep(poll.min(left));
        let remote = match c.store.remote_tip() {
            Ok(t) => t,
            Err(e) if e.kind == Kind::Offline => continue,
            Err(e) => return Err(e),
        };
        if remote.is_none() || remote == tip {
            continue;
        }
        let _lock = c.store.lock()?;
        match c.store.fetch() {
            Ok(()) => {}
            Err(e) if e.kind == Kind::Offline => continue,
            Err(e) => return Err(e),
        }
        let snap = c.store.read()?;
        let found: Vec<&MsgState> = snap
            .state
            .messages_since(cursor)
            .filter(|m| matches(m))
            .collect();
        if !found.is_empty() {
            print_messages(format, "wait", &found);
            return Ok(());
        }
        cursor = snap.remote_len;
        tip = snap.origin;
    }
}

pub fn tasks(format: Format) -> Result<()> {
    let c = ctx()?;
    let _lock = c.store.lock()?;
    let snap = fetch_read_deliver(&c.store)?;
    warn_rejected(&snap.state);
    let now = jiff::Timestamp::now();
    let rows = snap.state.task_summaries(now);
    let branches = |b: &[(String, String)]| {
        b.iter()
            .map(|(k, o)| format!("{k}={o}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    match format {
        Format::Json => {
            let items: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "task": r.task.task,
                        "lead": r.task.lead,
                        "plan": r.task.plan,
                        "age_secs": age_secs(&r.plan_at, now),
                        "open": r.open,
                        "working": r.working,
                        "for_human": r.for_human,
                        "stale": r.stale,
                        "branches": r.branches.iter().map(|(k, o)| json!({"branch": k, "owner": o})).collect::<Vec<_>>(),
                    })
                })
                .collect();
            out!("{}", envelope("tasks", Value::Array(items)));
        }
        Format::Text => {
            if rows.is_empty() {
                return Ok(());
            }
            out!("# task\tlead\tplan\tage\topen\tworking\tfor_human\tstale\tbranches");
            for r in &rows {
                out!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    r.task.task,
                    r.task.lead,
                    r.task.plan,
                    format_age(age_secs(&r.plan_at, now)),
                    r.open,
                    r.working,
                    or_dash(&r.for_human.join(",")),
                    or_dash(&r.stale.join(",")),
                    or_dash(&branches(&r.branches)),
                );
            }
        }
    }
    Ok(())
}

/// `task`: tasks by slug, closed ones too, with their messages (metadata).
pub fn task(format: Format, args: TaskArgs) -> Result<()> {
    let mut slugs: Vec<&str> = Vec::new();
    for s in &args.slugs {
        crate::record::check_task(s)?;
        if !slugs.contains(&s.as_str()) {
            slugs.push(s);
        }
    }
    let c = ctx()?;
    let _lock = c.store.lock()?;
    if !args.offline {
        c.store.fetch_or_warn()?;
    }
    let snap = c.store.read()?;
    warn_rejected(&snap.state);
    let now = jiff::Timestamp::now();
    let found: Vec<(&crate::board::TaskState, Vec<&MsgState>)> = slugs
        .iter()
        .filter_map(|s| snap.state.task(s))
        .map(|t| {
            let msgs = snap
                .state
                .messages()
                .filter(|m| m.msg.task == t.task)
                .collect();
            (t, msgs)
        })
        .collect();
    let related = |t: &crate::board::TaskState| {
        snap.state
            .message(&t.plan)
            .map(|p| p.msg.related.clone())
            .unwrap_or_default()
    };
    match format {
        Format::Json => {
            let items: Vec<Value> = found
                .iter()
                .map(|(t, msgs)| {
                    json!({
                        "task": t.task,
                        "lead": t.lead,
                        "lane": t.lane,
                        "plan": t.plan,
                        "closed": t.closed,
                        "close": t.close.clone().unwrap_or_default(),
                        "claimants": t.claimants,
                        "related": related(t),
                        "messages": msgs.iter().map(|m| inbox_json(m, now)).collect::<Vec<_>>(),
                    })
                })
                .collect();
            out!("{}", envelope("task", Value::Array(items)));
        }
        Format::Text => {
            for (t, msgs) in &found {
                let rel = related(t).iter().map(|r| field(r)).collect::<Vec<_>>();
                out!("# task\tlead\tlane\tplan\tclosed\tclose\trelated");
                out!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    t.task,
                    t.lead,
                    lane_name(&t.lane),
                    t.plan,
                    if t.closed { "yes" } else { "no" },
                    or_dash(t.close.as_deref().unwrap_or("")),
                    or_dash(&rel.join(","))
                );
                out!("{INBOX_HEADER}\treply_to\tsettled");
                for m in msgs {
                    out!(
                        "{}\t{}\t{}",
                        inbox_line(m, now),
                        or_dash(&m.msg.reply_to),
                        if m.settled { "yes" } else { "no" }
                    );
                }
            }
        }
    }
    Ok(())
}

/// `arm <id>`: local only. Arm this session for the task of a message that
/// this machine holds `working` (a new session takes over a claim).
pub fn arm(format: Format, args: IdArgs) -> Result<()> {
    let id = norm_id(&args.id)?;
    if !crate::identity::is_agent() || crate::hooks::env_keys().is_empty() {
        crate::fail!(
            Internal,
            "`baton arm` is for an agent session inside Claude Code"
        );
    }
    let c = ctx()?;
    let _lock = c.store.lock()?;
    c.store.fetch_or_warn()?;
    let snap = c.store.read()?;
    let Some(m) = snap.state.message(&id) else {
        crate::fail!(UnknownId, "no message {id}");
    };
    let machine = c.who.machine();
    if m.settled {
        crate::fail!(
            Rule,
            "rule arm: {id} is settled: its task {} is closed",
            m.msg.task
        );
    }
    if m.status != Status::Working {
        crate::fail!(
            Rule,
            "rule arm: {id} is {}; only a working claim is armed (take it instead)",
            m.status
        );
    }
    if m.addressee() != Some(machine) {
        crate::fail!(
            Rule,
            "rule arm: {id} is held by {}, not by {machine}",
            m.addressee().unwrap_or("-")
        );
    }
    crate::hooks::arm(&c.store, &[&id])?;
    match format {
        Format::Json => out!(
            "{}",
            envelope(
                "arm",
                json!([{ "id": id, "task": m.msg.task, "armed": true }])
            )
        ),
        Format::Text => out!("{id}"),
    }
    Ok(())
}

/// `info`: this machine's baton setup, for tools that call `baton`.
pub fn info(format: Format) -> Result<()> {
    let config = Config::load()?;
    let path = std::path::absolute(config.board_clone()?)?;
    let queued = if path.join(".git").exists() {
        let store = Store::open(&config, "")?;
        let _lock = store.lock()?;
        store.read()?.queued
    } else {
        0
    };
    let version = env!("CARGO_PKG_VERSION");
    match format {
        Format::Json => out!(
            "{}",
            envelope(
                "info",
                json!([{
                    "machine": config.machine,
                    "machines": config.machines,
                    "human": config.human,
                    "version": version,
                    "board": config.board,
                    "board_path": path,
                    "queued": queued,
                }])
            )
        ),
        Format::Text => {
            out!("# machine\tmachines\thuman\tversion\tboard_path\tqueued");
            out!(
                "{}\t{}\t{}\t{version}\t{}\t{queued}",
                config.machine,
                config.machines.join(","),
                config.human,
                field(&path.to_string_lossy())
            );
        }
    }
    Ok(())
}

pub fn human(format: Format, cmd: HumanCommand) -> Result<()> {
    if crate::identity::is_agent() || !std::io::stdin().is_terminal() {
        crate::fail!(
            Rule,
            "rule human-only: `baton human` is for the human at a terminal; refused inside Claude Code or without a TTY"
        );
    }
    let c = ctx()?;
    if !c.who.is_human() {
        crate::fail!(Rule, "rule human-only: not running as the human");
    }
    match cmd {
        HumanCommand::Post { post, allow_secret } => post_as(format, post, allow_secret),
        HumanCommand::Close(args) => close_with(format, &c, args),
        HumanCommand::Release(args) => set_status(
            format,
            &c,
            "release",
            &args.id,
            Status::Open,
            &WriteFlags::default(),
        ),
        HumanCommand::Handover { task, to } => {
            if !c.config.machines.contains(&to) {
                crate::fail!(Internal, "{to:?} is not a machine in the config");
            }
            let _lock = c.store.lock()?;
            let ev = Record::Event(Event::Lead(LeadEvent {
                id: new_id(),
                at: now(),
                by: c.who.from().to_owned(),
                task: task.clone(),
                lead: to,
            }));
            let id = ev.id().to_owned();
            let w = c
                .store
                .push_cas(&format!("lead {task}"), |_| Ok(vec![ev.clone()]))?;
            print_written(format, "human handover", &id, &w, &[]);
            Ok(())
        }
        HumanCommand::CloseTask { task } => {
            let _lock = c.store.lock()?;
            let id = new_id();
            let at = now();
            let w = c.store.push_cas(&format!("close-task {task}"), |state| {
                let (lead, lane) = state.task(&task).map_or_else(
                    || (c.config.machine.clone(), String::new()),
                    |t| (t.lead.clone(), t.lane.clone()),
                );
                Ok(vec![Record::Message(Message {
                    id: id.clone(),
                    at: at.clone(),
                    from: c.who.from().to_owned(),
                    to: lead,
                    lane,
                    task: task.clone(),
                    kind: MsgKind::CloseTask,
                    reply_to: String::new(),
                    related: Vec::new(),
                    branch: String::new(),
                    session: String::new(),
                    subject: format!("Task {task} closed by {}", c.config.human),
                    body: String::new(),
                })])
            })?;
            print_written(format, "human close-task", &id, &w, &[]);
            Ok(())
        }
    }
}

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::providers::log_usage::{has_timezone, parse_log_timestamp, usage_event_key};

pub(crate) fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(raw) = value.as_str() {
        parse_log_timestamp(raw)
    } else {
        DateTime::from_timestamp_millis(value.as_i64()?)
    }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.trim() == value
}

fn consistent_id<'a>(
    fields: impl IntoIterator<Item = Option<&'a Value>>,
) -> Result<Option<&'a str>, ()> {
    let mut result = None;
    for value in fields
        .into_iter()
        .flatten()
        .filter(|value| !value.is_null())
    {
        let id = value.as_str().filter(|s| valid_id(s)).ok_or(())?;
        if result.is_some_and(|prior| prior != id) {
            return Err(());
        }
        result = Some(id);
    }
    Ok(result)
}

fn parent_id<'a>(entry: &'a Value, message: &'a Value) -> Result<Option<&'a str>, ()> {
    consistent_id([
        entry.get("parentId"),
        entry.get("parent_id"),
        message.get("parentId"),
        message.get("parent_id"),
    ])
}

/// Only open turns retain request/response identifiers. A completion
/// carries a digest, never the raw association fields.
#[derive(Default)]
struct Keys<T> {
    parent: Option<T>,
    request: Option<T>,
    response: Option<T>,
}

impl<'a> Keys<&'a str> {
    fn read(entry: &'a Value, message: &'a Value, initiator: bool) -> Result<Self, ()> {
        Ok(Self {
            parent: if initiator {
                consistent_id([entry.get("id")])?
            } else {
                parent_id(entry, message)?
            },
            request: consistent_id([
                entry.get("request_id"),
                entry.get("requestId"),
                message.get("request_id"),
                message.get("requestId"),
            ])?,
            response: if initiator {
                None
            } else {
                consistent_id([
                    entry.get("responseId"),
                    entry.get("response_id"),
                    message.get("responseId"),
                    message.get("response_id"),
                ])?
            },
        })
    }

    fn owned(&self) -> Keys<String> {
        Keys {
            parent: self.parent.map(str::to_owned),
            request: self.request.map(str::to_owned),
            response: self.response.map(str::to_owned),
        }
    }

    fn agrees(&self, previous: &Keys<String>) -> bool {
        [
            (self.parent, previous.parent.as_deref()),
            (self.request, previous.request.as_deref()),
            (self.response, previous.response.as_deref()),
        ]
        .iter()
        .all(|(a, b)| a.is_none() || b.is_none() || a == b)
    }

    fn identifies(&self, previous: &Keys<String>) -> bool {
        self.agrees(previous)
            && (self
                .parent
                .is_some_and(|id| Some(id) == previous.parent.as_deref())
                || self
                    .request
                    .is_some_and(|id| Some(id) == previous.request.as_deref())
                || self
                    .response
                    .is_some_and(|id| Some(id) == previous.response.as_deref()))
    }
}

enum Source {
    User,
    Tool,
    Stream,
}

struct OpenTurn {
    serial: usize,
    previous: Option<usize>,
    start: i64,
    authored_ms: Option<i64>,
    last: i64,
    verified: bool,
    codex: bool,
    auxiliary: bool,
    source: Source,
    origin: Keys<String>,
    stream: Option<Keys<String>>,
}

impl OpenTurn {
    fn on_branch(&self, ancestor: Option<usize>) -> bool {
        ancestor == Some(self.serial)
            || (matches!(self.source, Source::Stream)
                && ancestor.is_some()
                && self.previous == ancestor)
    }

    fn matches(&self, reply: &Keys<&str>, on_branch: bool) -> bool {
        if on_branch {
            // The tree proves the parent relation even when the immediate
            // parent is a label or a stream snapshot, not the initiator.
            let ids = Keys {
                parent: None,
                request: reply.request,
                response: reply.response,
            };
            return ids.agrees(&self.origin) && self.stream.as_ref().is_none_or(|s| ids.agrees(s));
        }
        match &self.stream {
            Some(stream) => reply.identifies(stream) && reply.agrees(&self.origin),
            None => reply.identifies(&self.origin),
        }
    }

    fn legacy_pair(&self, reply: &Keys<&str>) -> bool {
        // An ordinary old-style conversation can establish an activity span
        // by adjacency, but cannot sign a repair. Never infer a stream's end.
        self.stream.is_none()
            && self.origin.request.is_none()
            && reply.parent.is_none()
            && reply.request.is_none()
    }

    fn digest(&self, session: Option<&str>) -> Option<String> {
        if !self.codex || (self.origin.parent.is_none() && self.origin.request.is_none()) {
            return None;
        }
        let session = session.filter(|id| valid_id(id))?;
        usage_event_key(&(
            match self.source {
                Source::User => "journal-request",
                Source::Tool => "journal-tool-result",
                Source::Stream => return None,
            },
            session,
            &self.origin.parent,
            &self.origin.request,
        ))
        .ok()
    }

    fn stream(&mut self, keys: &Keys<&str>, end: i64) {
        self.last = end;
        let stream = self.stream.get_or_insert_with(Keys::default);
        if let Some(parent) = keys.parent {
            stream.parent.get_or_insert_with(|| parent.to_owned());
        }
        if let Some(request) = keys.request {
            stream.request.get_or_insert_with(|| request.to_owned());
        }
        if let Some(response) = keys.response {
            stream.response.get_or_insert_with(|| response.to_owned());
        }
    }
}

pub(super) fn explicit_timezone(raw: &str) -> bool {
    let raw = raw.trim();
    raw.ends_with(" UTC") || has_timezone(raw)
}

struct Times {
    at: DateTime<Utc>,
    start: Option<i64>,
    verified: bool,
}

impl Times {
    fn read(entry: &Value, message: &Value, nested: bool) -> Option<Self> {
        let outer = entry.get("timestamp");
        let inner = if nested {
            message.get("timestamp")
        } else {
            None
        };
        let written = outer.and_then(timestamp);
        let started = inner.and_then(timestamp);
        let at = written.or(started)?;
        let end = at.timestamp_millis();
        // Keep legacy calendar metering compatible, but guessed offsets,
        // reversed records and malformed envelopes cannot end an open turn.
        let start = started
            .map(|t| t.timestamp_millis())
            .filter(|t| (1_000_000_000_000..=end).contains(t));
        let verified = end >= 1_000_000_000_000
            && (outer.is_none() || written.is_some())
            && (inner.is_none() || start.is_some())
            && [outer, inner]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .all(explicit_timezone);
        Some(Self {
            at,
            start,
            verified,
        })
    }
}

/// Transparent entries inherit a branch by value. Serials never move or get
/// reused when another branch completes and its pending slot is swapped out.
#[derive(Clone, Copy, Default)]
struct Branch {
    codex: Option<bool>,
    turn: Option<usize>,
}

struct Match {
    index: usize,
    linked: bool,
    start: i64,
    ancestors: Vec<usize>,
}

#[derive(Default)]
pub(crate) struct JournalActivity {
    omp: bool,
    // A duplicate id is not a unique parent, even if both rows have the
    // same provider. Legacy rows without parent fields use the linear hint.
    branches: HashMap<String, Option<Branch>>,
    next_turn: usize,
    codex: Option<bool>,
    pending: Vec<OpenTurn>,
    unmetered: Vec<(i64, i64)>,
    closed: Vec<OpenTurn>,
    incomplete: bool,
    time_verified: bool,
}

impl JournalActivity {
    pub(super) fn omp() -> Self {
        Self {
            omp: true,
            ..Self::default()
        }
    }

    pub(super) fn closed_start(&self) -> Option<i64> {
        self.closed.first().map(|turn| turn.start)
    }

    pub(crate) fn invalid(&mut self) {
        self.incomplete = true;
    }

    /// Only the span produced by the most recent observe, not unrelated
    /// parse failures in this file, determines whether its times are usable.
    pub(crate) fn time_verified(&self) -> bool {
        self.time_verified
    }

    fn unique_origin(&self, turn: &OpenTurn) -> bool {
        turn.origin.parent.as_ref().is_none_or(|id| {
            self.branches
                .get(id)
                .copied()
                .flatten()
                .and_then(|branch| branch.turn)
                == Some(turn.serial)
        })
    }

    pub(super) fn pending_links<'a>(
        &'a self,
        session_id: Option<&'a str>,
    ) -> impl Iterator<Item = (i64, i64, String)> + 'a {
        self.pending.iter().filter_map(move |turn| {
            if self.incomplete || !turn.verified || !self.unique_origin(turn) {
                return None;
            }
            Some((turn.start, i64::MAX, turn.digest(session_id)?))
        })
    }

    // The pi ledger stores one request per reply; never project a subset
    // of an OMP batch onto that single-request format.
    pub(crate) fn pending_link(&self, session_id: Option<&str>) -> Option<(i64, i64, String)> {
        if self.pending.len() != 1 {
            return None;
        }
        self.pending_links(session_id).next()
    }

    pub(crate) fn take_closed_link(&mut self, session_id: Option<&str>) -> Option<String> {
        let [turn] = self.closed.as_slice() else {
            return None;
        };
        let digest = turn.digest(session_id);
        self.closed.clear();
        digest
    }

    pub(super) fn take_closed_links(
        &mut self,
        session_id: Option<&str>,
    ) -> (Option<String>, Vec<(i64, String)>) {
        if self.closed.len() <= 1 {
            return (self.take_closed_link(session_id), Vec::new());
        }
        let mut closed = self.closed.drain(..);
        let Some(head) = closed.next().and_then(|turn| turn.digest(session_id)) else {
            return (None, Vec::new());
        };
        let mut rest = Vec::with_capacity(closed.len());
        for turn in closed {
            let Some(key) = turn.digest(session_id) else {
                return (None, Vec::new());
            };
            rest.push((turn.start, key));
        }
        (Some(head), rest)
    }

    fn begin(&mut self, entry: &Value, message: &Value, user: bool, branch: &mut Branch) {
        branch.codex = is_codex(message).or(branch.codex);
        let previous = branch.turn.take();
        let provider = branch.codex;
        if provider == Some(false) {
            return;
        }
        let Some(times) = Times::read(entry, message, true) else {
            self.invalid();
            return;
        };
        let keys = Keys::read(entry, message, true);
        self.incomplete |= !times.verified || keys.is_err();
        let start = times.at.timestamp_millis();
        branch.turn = Some(self.next_turn);
        self.pending.push(OpenTurn {
            serial: self.next_turn,
            previous,
            start,
            authored_ms: if self.omp && user { times.start } else { None },
            last: start,
            verified: times.verified && keys.is_ok(),
            codex: provider == Some(true),
            auxiliary: false,
            source: if user { Source::User } else { Source::Tool },
            origin: keys.unwrap_or_default().owned(),
            stream: None,
        });
        self.next_turn += 1;
    }

    /// Match one specific open turn, not the most recently appended row.
    /// Concurrent streams may finish in either order. Malformed or ambiguous
    /// replies remain metered independently but cannot consume a pending turn.
    fn matching(
        &mut self,
        keys: &Keys<&str>,
        auxiliary: bool,
        times: &Times,
        streaming: bool,
        metered_completion: bool,
        parent: Option<Branch>,
    ) -> Option<Match> {
        let mut found = None;
        let mut count = 0;
        let mut only = None;
        let ancestor = parent.and_then(|branch| branch.turn);
        let mut on_branch = false;
        for (index, turn) in self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, turn)| turn.auxiliary == auxiliary)
        {
            count += 1;
            only = Some(index);
            let related = turn.on_branch(ancestor);
            on_branch |= related;
            if turn.matches(keys, related) && found.replace(index).is_some() {
                self.invalid();
                return None;
            }
        }
        let linked = found.is_some();
        if !linked && !streaming && count == 1 {
            // Legacy pi journals also spell an absent parent as JSON null.
            // Adjacency establishes a span, never a linked completion.
            found = only.filter(|&i| self.pending[i].legacy_pair(keys));
        }
        let Some(index) = found else {
            if count != 0 && !streaming && (parent.is_none() || keys.parent.is_none() || on_branch)
            {
                self.invalid();
            }
            return None;
        };
        let turn = &self.pending[index];
        let mut plan = Match {
            index,
            linked: linked && self.unique_origin(turn),
            start: turn.start,
            ancestors: Vec::new(),
        };
        if !turn.verified || times.at.timestamp_millis() < turn.last {
            self.invalid();
            return None;
        }
        if !streaming && !matches!(turn.source, Source::Stream) {
            // Validate the entire path before consuming even its tail. A
            // sibling may share the prefix for metering, not for attestation
            // or for relaxing the reply's inner clock.
            let request = keys
                .request
                .or(turn.origin.request.as_deref())
                .or_else(|| turn.stream.as_ref()?.request.as_deref());
            let mut unique = turn.on_branch(ancestor) && turn.stream.is_none();
            let mut child = turn;
            while let Some(serial) = child.previous {
                let Some(i) = self.pending.iter().rposition(|t| t.serial == serial) else {
                    break;
                };
                let prior = &self.pending[i];
                if prior.stream.is_some()
                    || prior.auxiliary != auxiliary
                    || (prior.origin.request.is_some()
                        && prior.origin.request.as_deref() != request)
                {
                    unique = false;
                    break;
                }
                if !prior.verified || prior.last > child.start {
                    self.invalid();
                    return None;
                }
                unique &= self.unique_origin(prior)
                    && !self.pending.iter().any(|other| {
                        other.previous == Some(serial) && other.serial != child.serial
                    });
                plan.ancestors.push(i);
                plan.start = prior.start;
                child = prior;
            }
            if !plan.ancestors.is_empty() {
                plan.linked &= unique
                    && !self
                        .pending
                        .iter()
                        .any(|other| other.previous == Some(turn.serial));
            }
        }
        let earliest = if plan.linked { plan.start } else { turn.start };
        if let Some(early) = times.start.filter(|&ms| ms < earliest) {
            // OMP can dispatch a request before its user row is flushed.
            // Both inner clocks and both write clocks must be ordered on
            // one proven branch. Never use a clock tolerance or adjacency.
            if !metered_completion
                || !plan.linked
                || !turn.on_branch(ancestor)
                || turn.stream.is_some()
                || !plan.ancestors.is_empty()
                || turn.authored_ms.is_none_or(|at| at > early)
                || self.pending.iter().any(|other| {
                    other.previous == Some(turn.serial) || turn.previous == Some(other.serial)
                })
            {
                self.invalid();
                return None;
            }
            plan.start = early;
        }
        Some(plan)
    }

    fn close(&mut self, mut plan: Match, attest: bool) {
        if plan.ancestors.is_empty() {
            let turn = self.pending.swap_remove(plan.index);
            if attest && plan.linked {
                self.closed.push(turn);
            }
            return;
        }
        // Descending removals preserve every remaining index, including
        // after an unrelated branch previously swapped a pending slot.
        plan.ancestors.push(plan.index);
        plan.ancestors.sort_unstable();
        for index in plan.ancestors.into_iter().rev() {
            let turn = self.pending.swap_remove(index);
            if attest && plan.linked {
                self.closed.push(turn);
            }
        }
        self.closed.sort_unstable_by_key(|turn| turn.serial);
    }

    pub(crate) fn observe(&mut self, entry: &Value) -> Option<(DateTime<Utc>, Option<i64>)> {
        self.closed.clear();
        self.time_verified = false;
        let kind = entry.get("type")?.as_str()?;
        let message = if kind == "message" {
            let Some(message) = entry.get("message") else {
                self.invalid();
                return None;
            };
            message
        } else {
            entry
        };
        let parent = parent_id(entry, message);
        let inherited = parent
            .ok()
            .flatten()
            .and_then(|id| self.branches.get(id).copied());
        let ambiguous = parent.is_err() || matches!(inherited, Some(None));
        let root = parent == Ok(None)
            && (entry.get("parentId").is_some() || entry.get("parent_id").is_some());
        let inherited = inherited.flatten().or_else(|| root.then(Branch::default));
        let mut branch = inherited.unwrap_or_default();
        if parent == Ok(None) && !root {
            branch.codex = self.codex;
        }
        let role = message.get("role").and_then(Value::as_str);
        let span = match kind {
            "model_change" => {
                self.codex = is_codex(entry);
                branch.codex = self.codex;
                None
            }
            "message" if matches!(role, Some("user" | "toolResult")) => {
                self.incomplete |= ambiguous;
                self.begin(entry, message, role == Some("user"), &mut branch);
                None
            }
            "message" if role == Some("assistant") => {
                self.codex = is_codex(message);
                branch.codex = self.codex;
                branch.turn = None;
                self.reply(entry, message, inherited, ambiguous, &mut branch)
            }
            "model_usage" => self.reply(entry, entry, None, ambiguous, &mut Branch::default()),
            "message" if role.is_none() => {
                self.invalid();
                return None;
            }
            // OMP extensions and non-initiating roles (e.g. developer)
            // advance the tree without replacing the active request.
            _ => None,
        };
        if let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
        {
            self.branches
                .entry(id.to_owned())
                .and_modify(|prior| *prior = None)
                .or_insert((!ambiguous).then_some(branch));
        }
        span
    }

    fn reply(
        &mut self,
        entry: &Value,
        message: &Value,
        parent: Option<Branch>,
        ambiguous: bool,
        branch: &mut Branch,
    ) -> Option<(DateTime<Utc>, Option<i64>)> {
        let auxiliary = entry.get("type")?.as_str()? == "model_usage";
        let reason = message.get("stopReason").and_then(Value::as_str);
        let pending = matches!(reason, Some("pending" | "streaming" | "in_progress"));
        match is_codex(message) {
            Some(false) => {
                if !pending && self.pending.iter().any(|turn| turn.auxiliary == auxiliary) {
                    // Only an unassigned prompt can turn out to belong to a
                    // foreign provider. A known separate branch is unrelated.
                    let times = Times::read(entry, message, !auxiliary);
                    let keys = Keys::read(entry, message, false);
                    let (Some(times), Ok(keys)) = (times.filter(|t| t.verified), keys) else {
                        self.invalid();
                        return None;
                    };
                    if ambiguous {
                        self.invalid();
                    } else if let Some(plan) =
                        self.matching(&keys, auxiliary, &times, false, false, parent)
                    {
                        if self.pending[plan.index].codex
                            || plan.ancestors.iter().any(|&i| self.pending[i].codex)
                        {
                            self.invalid();
                        } else {
                            self.close(plan, false);
                        }
                    }
                }
                return None;
            }
            None => {
                self.invalid();
                return None;
            }
            Some(true) => {}
        }
        let Some(times) = Times::read(entry, message, !auxiliary) else {
            self.invalid();
            return None;
        };
        let end = times.at.timestamp_millis();
        self.time_verified = times.verified;
        let mut start = times.start;
        let terminal = matches!(
            reason,
            Some("stop" | "length" | "toolUse" | "aborted" | "error")
        );
        let missing = !message.get("usage").is_some_and(Value::is_object);
        let streaming = pending || (missing && !terminal);
        let keys = Keys::read(entry, message, false);
        let known_state =
            pending || terminal || message.get("stopReason").is_none_or(Value::is_null);
        let certain = times.verified && keys.is_ok() && !ambiguous && known_state;
        self.incomplete |= !certain;
        let keys = keys.unwrap_or_default();
        let matched = if certain {
            let metered_completion =
                !missing && matches!(reason, Some("stop" | "length" | "toolUse"));
            self.matching(
                &keys,
                auxiliary,
                &times,
                streaming,
                metered_completion,
                parent,
            )
        } else {
            None
        };
        if streaming {
            self.incomplete |= !pending;
            if let Some(plan) = matched {
                let turn = &mut self.pending[plan.index];
                turn.codex = true;
                turn.stream(&keys, end);
                branch.turn = Some(turn.serial);
            } else {
                branch.turn = Some(self.next_turn);
                self.pending.push(OpenTurn {
                    serial: self.next_turn,
                    previous: parent.and_then(|branch| branch.turn),
                    start: start.unwrap_or(end),
                    authored_ms: None,
                    last: end,
                    verified: certain,
                    auxiliary,
                    codex: true,
                    source: Source::Stream,
                    origin: Keys::default(),
                    stream: Some(keys.owned()),
                });
                self.next_turn += 1;
            }
            return None;
        }
        if let Some(plan) = matched {
            start = Some(plan.start);
            let attest = !missing && !self.incomplete && plan.start < end;
            self.close(plan, attest);
        }
        if missing {
            // A terminal cancellation/error can have no usage object. It is
            // still activity, but cannot become a metered fact or repair.
            self.incomplete |= message.get("usage").is_some_and(|v| !v.is_null());
            self.unmetered.push((start.unwrap_or(end), end));
            return None;
        }
        Some((times.at, start.filter(|ms| *ms < end)))
    }

    /// Return scan integrity separately from in-flight activity. All open
    /// intervals remain vetoes, even when more than one prevents a repair.
    pub(crate) fn finish(self, activity: &mut Vec<(i64, i64)>) -> bool {
        let mut complete = !self.incomplete;
        activity.extend(self.unmetered);
        for turn in self.pending {
            activity.push((turn.start, i64::MAX));
            complete &= turn.codex && turn.start >= 1_000_000_000_000;
        }
        complete
    }
}

fn is_codex(message: &Value) -> Option<bool> {
    let provider = message.get("provider")?.as_str()?;
    valid_id(provider).then_some(provider == "openai-codex")
}

#[cfg(test)]
mod tests;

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

/// Borrow the current row's identifiers. Only open turns need to own them;
/// a retained completion carries a digest, never these raw association fields.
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
                consistent_id([
                    entry.get("parentId"),
                    entry.get("parent_id"),
                    message.get("parentId"),
                    message.get("parent_id"),
                ])?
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

struct OpenTurn {
    start: i64,
    last: i64,
    time_verified: bool,
    codex: bool,
    auxiliary: bool,
    user: bool,
    origin: Keys<String>,
    stream: Option<Keys<String>>,
}

impl OpenTurn {
    fn matches(&self, reply: &Keys<&str>) -> bool {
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
        if !self.user
            || !self.codex
            || (self.origin.parent.is_none() && self.origin.request.is_none())
        {
            return None;
        }
        let session = session.filter(|id| valid_id(id))?;
        usage_event_key(&(
            "journal-request",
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
                .all(|raw| {
                    let raw = raw.trim();
                    raw.ends_with(" UTC") || has_timezone(raw)
                });
        Some(Self {
            at,
            start,
            verified,
        })
    }
}

#[derive(Default)]
pub(crate) struct JournalActivity {
    codex: Option<bool>,
    pending: Vec<OpenTurn>,
    closed: Option<OpenTurn>,
    incomplete: bool,
    time_verified: bool,
}

impl JournalActivity {
    pub(crate) fn invalid(&mut self) {
        self.incomplete = true;
    }

    /// Only the span produced by the most recent observe, not unrelated
    /// parse failures in this file, determines whether its times are usable.
    pub(crate) fn time_verified(&self) -> bool {
        self.time_verified
    }

    pub(crate) fn pending_link(&self, session_id: Option<&str>) -> Option<(i64, i64, String)> {
        let [turn] = self.pending.as_slice() else {
            return None;
        };
        if self.incomplete {
            return None;
        }
        Some((turn.start, i64::MAX, turn.digest(session_id)?))
    }

    pub(crate) fn take_closed_link(&mut self, session_id: Option<&str>) -> Option<String> {
        self.closed.take()?.digest(session_id)
    }

    fn begin(&mut self, entry: &Value, message: &Value, user: bool) {
        let provider = is_codex(message).or(self.codex);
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
        self.pending.push(OpenTurn {
            start,
            last: start,
            time_verified: times.verified,
            codex: provider == Some(true),
            auxiliary: false,
            user,
            origin: keys.unwrap_or_default().owned(),
            stream: None,
        });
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
    ) -> Option<(usize, bool)> {
        let mut found = None;
        let mut count = 0;
        let mut only = None;
        for (index, turn) in self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, turn)| turn.auxiliary == auxiliary)
        {
            count += 1;
            only = Some(index);
            if turn.matches(keys) && found.replace(index).is_some() {
                self.invalid();
                return None;
            }
        }
        let linked = found.is_some();
        if !linked && !streaming && count == 1 {
            found = only.filter(|&i| self.pending[i].legacy_pair(keys));
        }
        let Some(index) = found else {
            if count != 0 && !streaming {
                self.invalid();
            }
            return None;
        };
        let turn = &self.pending[index];
        if times.at.timestamp_millis() < turn.last || times.start.is_some_and(|ms| ms < turn.start)
        {
            self.invalid();
            return None;
        }
        Some((index, linked))
    }

    pub(crate) fn observe(&mut self, entry: &Value) -> Option<(DateTime<Utc>, Option<i64>)> {
        self.closed = None;
        self.time_verified = false;
        let kind = entry.get("type")?.as_str()?;
        let auxiliary = kind == "model_usage";
        let message = match kind {
            "model_change" => {
                self.codex = is_codex(entry);
                return None;
            }
            "message" => {
                let Some(message) = entry.get("message") else {
                    self.invalid();
                    return None;
                };
                match message.get("role").and_then(Value::as_str) {
                    Some(role @ ("user" | "toolResult")) => {
                        self.begin(entry, message, role == "user");
                        return None;
                    }
                    Some("assistant") => self.codex = is_codex(message),
                    _ => return None,
                }
                message
            }
            "model_usage" => entry,
            _ => return None,
        };
        match is_codex(message) {
            Some(false) => {
                if self.pending.iter().any(|turn| turn.auxiliary == auxiliary) {
                    // A user with no provider context may belong to a different
                    // provider. Never discard other outstanding requests.
                    let matched = Times::read(entry, message, !auxiliary)
                        .filter(|times| times.verified)
                        .and_then(|times| {
                            let keys = Keys::read(entry, message, false).ok()?;
                            self.matching(&keys, auxiliary, &times, false)
                        });
                    match matched {
                        Some((i, _)) if !self.pending[i].codex => {
                            self.pending.swap_remove(i);
                        }
                        _ => self.invalid(),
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
        let pending = matches!(
            message.get("stopReason").and_then(Value::as_str),
            Some("pending" | "streaming" | "in_progress")
        );
        let missing = !message.get("usage").is_some_and(Value::is_object);
        if !pending && !missing && self.pending.is_empty() {
            self.incomplete |= !times.verified;
            return Some((times.at, start.filter(|ms| *ms < end)));
        }
        let keys = Keys::read(entry, message, false);
        let certain = times.verified && keys.is_ok();
        self.incomplete |= !certain;
        let keys = keys.unwrap_or_default();
        let matched = if certain {
            self.matching(&keys, auxiliary, &times, pending || missing)
        } else {
            None
        };
        if pending || missing {
            self.incomplete |= !pending;
            if let Some((i, _)) = matched {
                let turn = &mut self.pending[i];
                turn.codex = true;
                turn.stream(&keys, end);
            } else {
                self.pending.push(OpenTurn {
                    start: start.unwrap_or(end),
                    last: end,
                    time_verified: times.verified,
                    auxiliary,
                    codex: true,
                    user: false,
                    origin: Keys::default(),
                    stream: Some(keys.owned()),
                });
            }
            return None;
        }
        if let Some((index, linked)) = matched {
            let turn = self.pending.swap_remove(index);
            self.time_verified &= turn.time_verified;
            start = Some(start.map_or(turn.start, |ms| ms.min(turn.start)));
            if linked && !self.incomplete && start == Some(turn.start) && turn.start < end {
                self.closed = Some(turn);
            }
        }
        Some((times.at, start.filter(|ms| *ms < end)))
    }

    /// Return scan integrity separately from in-flight activity. All open
    /// intervals remain vetoes, even when more than one prevents a repair.
    pub(crate) fn finish(self, activity: &mut Vec<(i64, i64)>) -> bool {
        let mut complete = !self.incomplete;
        for turn in self.pending {
            activity.push((turn.start, i64::MAX));
            complete &= turn.codex && turn.start >= 1_000_000_000_000;
        }
        complete
    }
}

fn is_codex(message: &Value) -> Option<bool> {
    Some(message.get("provider")?.as_str()? == "openai-codex")
}

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::Duration,
};

use rusqlite::{types::ValueRef, Connection, OpenFlags, Row};
use serde_json::Value;

use super::record::{
    parse_message, parse_part, OpenCodeUsageEvent, ParsedMessage, ParsedPart,
    EPOCH_MILLISECONDS_THRESHOLD,
};

const PROVIDER_JSON: &str = "COALESCE(\
    json_extract(m.data,'$.providerID'),\
    json_extract(m.data,'$.providerId'),\
    json_extract(m.data,'$.provider_id'),\
    json_extract(m.data,'$.model.providerID'),\
    json_extract(m.data,'$.model.providerId'))";

const V2_HOSTED: &str = "m.type = 'assistant'
    AND CASE WHEN json_valid(m.data) THEN json_extract(m.data,'$.model.providerID') END
        IN ('opencode-go','opencode')";

#[derive(Debug, Default)]
pub(crate) struct DatabaseUsage {
    pub(crate) events: Vec<OpenCodeUsageEvent>,
}

pub(crate) enum DatabaseRead {
    Missing,
    Usable(DatabaseUsage),
}

pub(crate) fn read_database(path: &Path, cutoff_ms: i64) -> Result<DatabaseRead, ()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DatabaseRead::Missing)
        }
        Err(_) => return Err(()),
    }

    let connection = open_read_only(path)?;
    // A migration can leave either table absent or unreadable. Never discard a
    // usable generation, and let the scanner merge copies by their original IDs.
    let events = match (
        load_v1_events(&connection, cutoff_ms),
        load_v2_events(&connection, cutoff_ms),
    ) {
        (Ok(mut events), Ok(v2)) => {
            events.extend(v2);
            events
        }
        (Ok(events), Err(())) | (Err(()), Ok(events)) => events,
        (Err(()), Err(())) => return Err(()),
    };
    Ok(DatabaseRead::Usable(DatabaseUsage { events }))
}

fn load_v1_events(connection: &Connection, cutoff_ms: i64) -> Result<Vec<OpenCodeUsageEvent>, ()> {
    let schema = inspect_v1_schema(connection)?;
    let messages = load_messages(connection, &schema, cutoff_ms)?;
    let mut parts = load_parts(connection, &schema, cutoff_ms, &messages)?;

    let mut events = Vec::with_capacity(messages.len());
    for message in messages {
        let message_parts = parts.remove(&message.message_id).unwrap_or_default();
        events.push(OpenCodeUsageEvent {
            message,
            parts: message_parts,
        });
    }
    Ok(events)
}

fn load_v2_events(connection: &Connection, cutoff_ms: i64) -> Result<Vec<OpenCodeUsageEvent>, ()> {
    check_v2_schema(connection)?;
    // V2 totals live on the assistant row. Do not read the body, model options
    // or legacy parts. A missing/null cost must remain absent for repricing.
    let filter = timestamp_filter("m.time_created");
    let sql = format!(
        "SELECT m.id, m.session_id, m.time_created,
            json_patch(json_object(
                'role', 'assistant',
                'model', json_object(
                    'providerID', m.data -> '$.model.providerID',
                    'id', m.data -> '$.model.id',
                    'modelID', m.data -> '$.model.modelID',
                    'modelId', m.data -> '$.model.modelId'),
                'tokens', json_object(
                    'total', m.data -> '$.tokens.total',
                    'input', m.data -> '$.tokens.input',
                    'output', m.data -> '$.tokens.output',
                    'reasoning', m.data -> '$.tokens.reasoning',
                    'cache', json_object(
                        'read', m.data -> '$.tokens.cache.read',
                        'write', m.data -> '$.tokens.cache.write'))),
                json_object('cost', m.data -> '$.cost'))
         FROM session_message m{filter} AND {V2_HOSTED}"
    );
    let mut events = Vec::new();
    query_messages(connection, &sql, true, cutoff_ms, |message| {
        events.push(OpenCodeUsageEvent {
            message,
            parts: Vec::new(),
        });
    })?;
    Ok(events)
}

pub(crate) fn has_hosted_usage(path: &Path) -> Result<bool, ()> {
    let connection = open_read_only(path)?;
    let v2 = has_v2_hosted_usage(&connection);
    if v2 == Ok(true) {
        return v2;
    }
    has_v1_hosted_usage(&connection).or(v2)
}

fn has_v2_hosted_usage(connection: &Connection) -> Result<bool, ()> {
    check_v2_schema(connection)?;
    let sql = format!(
        "SELECT m.id, m.session_id, m.time_created FROM session_message m WHERE {V2_HOSTED}"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| ())?;
    let mut rows = statement.query([]).map_err(|_| ())?;
    while let Some(row) = rows.next().map_err(|_| ())? {
        if row_text(row, 0).is_some_and(|id| !id.trim().is_empty())
            && row_text(row, 1).is_some_and(|id| !id.trim().is_empty())
            && row_i64(row, 2)
                .and_then(super::record::timestamp_from_number)
                .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_v1_hosted_usage(connection: &Connection) -> Result<bool, ()> {
    let schema = inspect_v1_schema(connection)?;
    let join = schema.session_join_sql();
    let cost = hosted_cost_sql(schema.part.is_some());
    let sql = format!(
        "SELECT EXISTS(\
            SELECT 1 FROM message m{join} \
            WHERE json_valid(m.data) \
              AND json_extract(m.data,'$.role') = 'assistant' \
              AND {PROVIDER_JSON} IN ('opencode-go','opencode') \
              AND {cost} \
            LIMIT 1)"
    );
    connection
        .query_row(&sql, [], |row| row.get::<_, bool>(0))
        .map_err(|_| ())
}

fn numeric_cost_sql(alias: &str) -> String {
    format!(
        "((json_type({alias}.data,'$.cost') IN ('integer','real') \
            AND json_extract({alias}.data,'$.cost') >= 0) OR \
          (json_type({alias}.data,'$.costUSD') IN ('integer','real') \
            AND json_extract({alias}.data,'$.costUSD') >= 0))"
    )
}

fn hosted_cost_sql(has_parts: bool) -> String {
    let message_cost = numeric_cost_sql("m");
    if !has_parts {
        return message_cost;
    }
    let part_cost = numeric_cost_sql("p");
    format!(
        "({message_cost} OR EXISTS(\
            SELECT 1 FROM part p \
            WHERE p.message_id = m.id \
              AND json_valid(p.data) \
              AND json_extract(p.data,'$.type') IN ('step-finish','step_finish') \
              AND {part_cost}))"
    )
}

fn open_read_only(path: &Path) -> Result<Connection, ()> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| ())?;
    connection
        .busy_timeout(Duration::from_millis(150))
        .map_err(|_| ())?;
    Ok(connection)
}

struct DatabaseSchema {
    message_time_created: bool,
    join_sessions: bool,
    part: Option<PartSchema>,
}

struct PartSchema {
    time_created: bool,
}

impl DatabaseSchema {
    fn session_join_sql(&self) -> &'static str {
        if self.join_sessions {
            " INNER JOIN session s ON s.id = m.session_id"
        } else {
            ""
        }
    }
}

fn check_v2_schema(connection: &Connection) -> Result<(), ()> {
    let columns = table_columns(connection, "session_message")?.ok_or(())?;
    ["id", "session_id", "type", "time_created", "data"]
        .iter()
        .all(|column| columns.contains(*column))
        .then_some(())
        .ok_or(())
}

fn inspect_v1_schema(connection: &Connection) -> Result<DatabaseSchema, ()> {
    let message = table_columns(connection, "message")?
        .filter(|columns| {
            ["id", "session_id", "data"]
                .iter()
                .all(|column| columns.contains(*column))
        })
        .ok_or(())?;
    let join_sessions =
        table_columns(connection, "session")?.is_some_and(|columns| columns.contains("id"));
    let part = table_columns(connection, "part")?.and_then(|columns| {
        (columns.contains("message_id") && columns.contains("data")).then(|| PartSchema {
            time_created: columns.contains("time_created"),
        })
    });
    Ok(DatabaseSchema {
        message_time_created: message.contains("time_created"),
        join_sessions,
        part,
    })
}

fn table_columns(connection: &Connection, table: &str) -> Result<Option<HashSet<String>>, ()> {
    let exists = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| ())?;
    if !exists {
        return Ok(None);
    }

    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|_| ())?;
    let mut rows = statement.query([]).map_err(|_| ())?;
    let mut columns = HashSet::new();
    while let Some(row) = rows.next().map_err(|_| ())? {
        if let Some(name) = row_text(row, 1) {
            columns.insert(name.to_owned());
        }
    }
    Ok(Some(columns))
}

fn load_messages(
    connection: &Connection,
    schema: &DatabaseSchema,
    cutoff_ms: i64,
) -> Result<Vec<ParsedMessage>, ()> {
    let time = if schema.message_time_created {
        "m.time_created"
    } else {
        "NULL"
    };
    let join = schema.session_join_sql();
    let filter = if schema.message_time_created {
        timestamp_filter("m.time_created")
    } else {
        String::new()
    };
    let sql = format!("SELECT m.id, m.session_id, {time}, m.data FROM message m{join}{filter}");
    let mut messages = Vec::new();
    query_messages(
        connection,
        &sql,
        schema.message_time_created,
        cutoff_ms,
        |message| {
            messages.push(message);
        },
    )?;
    Ok(messages)
}

fn query_messages(
    connection: &Connection,
    sql: &str,
    has_timestamp: bool,
    cutoff_ms: i64,
    mut push: impl FnMut(ParsedMessage),
) -> Result<(), ()> {
    let mut statement = connection.prepare(sql).map_err(|_| ())?;
    let mut rows = if has_timestamp {
        statement
            .query(rusqlite::params![
                cutoff_ms,
                cutoff_ms.div_euclid(1_000),
                EPOCH_MILLISECONDS_THRESHOLD
            ])
            .map_err(|_| ())?
    } else {
        statement.query([]).map_err(|_| ())?
    };
    while let Some(row) = rows.next().map_err(|_| ())? {
        let Some(message_id) = row_text(row, 0).and_then(non_empty) else {
            continue;
        };
        let Some(session_id) = row_text(row, 1).and_then(non_empty) else {
            continue;
        };
        let column_timestamp = row_i64(row, 2);
        let Some(data) = row_text(row, 3) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let Some(message) = parse_message(session_id, message_id, column_timestamp, &value) else {
            continue;
        };
        if message.timestamp.timestamp_millis() >= cutoff_ms {
            push(message);
        }
    }
    Ok(())
}

fn load_parts(
    connection: &Connection,
    schema: &DatabaseSchema,
    cutoff_ms: i64,
    messages: &[ParsedMessage],
) -> Result<HashMap<String, Vec<ParsedPart>>, ()> {
    let Some(part_schema) = &schema.part else {
        return Ok(HashMap::new());
    };
    let message_ids = messages
        .iter()
        .map(|message| message.message_id.as_str())
        .collect::<HashSet<_>>();
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let filter = if schema.message_time_created {
        timestamp_filter("m.time_created")
    } else if part_schema.time_created {
        timestamp_filter("p.time_created")
    } else {
        String::new()
    };
    let sql = format!(
        "SELECT p.message_id, p.data FROM part p \
         INNER JOIN message m ON m.id = p.message_id{filter}"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| ())?;
    let mut rows = if schema.message_time_created || part_schema.time_created {
        statement
            .query(rusqlite::params![
                cutoff_ms,
                cutoff_ms.div_euclid(1_000),
                EPOCH_MILLISECONDS_THRESHOLD
            ])
            .map_err(|_| ())?
    } else {
        statement.query([]).map_err(|_| ())?
    };
    let mut parts = HashMap::<String, Vec<ParsedPart>>::new();
    while let Some(row) = rows.next().map_err(|_| ())? {
        let Some(message_id) = row_text(row, 0) else {
            continue;
        };
        if !message_ids.contains(message_id) {
            continue;
        }
        let Some(data) = row_text(row, 1) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let Some(part) = parse_part(&value) else {
            continue;
        };
        parts.entry(message_id.to_owned()).or_default().push(part);
    }
    Ok(parts)
}

fn timestamp_filter(column: &str) -> String {
    format!(" WHERE ({column} >= ?1 OR ({column} >= ?2 AND {column} < ?3))")
}

fn row_text<'a>(row: &'a Row<'_>, index: usize) -> Option<&'a str> {
    match row.get_ref(index).ok()? {
        ValueRef::Text(value) | ValueRef::Blob(value) => std::str::from_utf8(value).ok(),
        _ => None,
    }
}

fn row_i64(row: &Row<'_>, index: usize) -> Option<i64> {
    match row.get_ref(index).ok()? {
        ValueRef::Integer(value) => Some(value),
        ValueRef::Real(value) if value.is_finite() => Some(value.trunc() as i64),
        ValueRef::Text(value) => std::str::from_utf8(value).ok()?.parse().ok(),
        _ => None,
    }
}

fn non_empty(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref().trim();
    (!value.is_empty()).then(|| value.to_owned())
}

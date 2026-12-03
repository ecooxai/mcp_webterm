use super::{db, encoded};
use crate::config::Config;
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

// Keep the newest screenshots within this limit, independently of call metadata.
const KEEP_FRAME_BYTES: i64 = 512 * 1024 * 1024;
const TASK_ID: &str = "CASE WHEN c.task_id IS NOT NULL THEN 'task-'||c.task_id
    WHEN trim(c.task)='' THEN 'untracked' ELSE 'legacy-'||hex(c.task) END";

pub(super) fn create_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS computer_frame_images(
            id INTEGER PRIMARY KEY,
            mime TEXT NOT NULL,
            byte_count INTEGER NOT NULL,
            data BLOB NOT NULL
         );
         CREATE INDEX IF NOT EXISTS computer_frame_images_size ON computer_frame_images(byte_count);
         CREATE TABLE IF NOT EXISTS computer_call_frames(
            call_id INTEGER NOT NULL REFERENCES calls(id) ON DELETE CASCADE,
            frame_index INTEGER NOT NULL,
            image_id INTEGER REFERENCES computer_frame_images(id) ON DELETE SET NULL,
            width INTEGER,
            height INTEGER,
            PRIMARY KEY(call_id,frame_index)
         );
         CREATE INDEX IF NOT EXISTS computer_call_frames_image ON computer_call_frames(image_id,call_id);",
    )?;
    Ok(())
}

pub(super) fn migrate_legacy(db: &mut Connection, config: &Config) -> Result<()> {
    if db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? >= 1 {
        return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? >= 1 {
        return Ok(());
    }

    // Older tool logs usually retained the image block with its bytes redacted.
    // Preserve that distinction and recover any image data still present.
    let legacy_ids: Vec<i64> = tx.prepare(
        "SELECT id FROM calls WHERE tool='computer_use' AND output IS NOT NULL ORDER BY id",
    )?.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    for id in legacy_ids {
        let output: String = tx.query_row("SELECT output FROM calls WHERE id=?1", [id], |r| r.get(0))?;
        let Ok(output) = serde_json::from_str(&output) else {
            continue;
        };
        store_frames(&tx, id, &output)?;
        tx.execute(
            "UPDATE calls SET output=?2 WHERE id=?1",
            params![id, encoded(config, &output)],
        )?;
    }
    prune_frames(&tx, true)?;
    tx.pragma_update(None, "user_version", 1)?;
    tx.commit()?;
    Ok(())
}

fn image_mime(value: &str) -> Option<&'static str> {
    match value {
        "image/jpeg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

pub(super) fn store_frames(db: &Connection, id: i64, output: &Value) -> Result<()> {
    let Some(content) = output.get("content").and_then(Value::as_array) else {
        return Ok(());
    };
    for (index, frame) in content.iter().enumerate() {
        if frame.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let mime = frame.get("mimeType").and_then(Value::as_str).and_then(image_mime);
        let mut image_id = None;
        if let Some(mime) = mime
            && let Some(data) = frame.get("data").and_then(Value::as_str)
            && let Ok(data) = STANDARD.decode(data)
            && !data.is_empty()
            && data.len() as i64 <= KEEP_FRAME_BYTES
        {
            let byte_count = data.len() as i64;
            image_id = db.query_row(
                "SELECT id FROM computer_frame_images WHERE byte_count=?1 AND mime=?2 AND data=?3 LIMIT 1",
                params![byte_count, mime, data],
                |r| r.get(0),
            ).optional()?;
            if image_id.is_none() {
                db.execute(
                    "INSERT INTO computer_frame_images(mime,byte_count,data) VALUES(?1,?2,?3)",
                    params![mime, byte_count, data],
                )?;
                image_id = Some(db.last_insert_rowid());
            }
        }
        let dimension = |field| {
            frame.get(field).and_then(Value::as_u64)
                .or_else(|| output["structuredContent"].get(field).and_then(Value::as_u64))
                .and_then(|value| u32::try_from(value).ok())
        };
        db.execute(
            "INSERT OR IGNORE INTO computer_call_frames(call_id,frame_index,image_id,width,height)
             VALUES(?1,?2,?3,?4,?5)",
            params![id, index as i64, image_id, dimension("width"), dimension("height")],
        )?;
    }
    Ok(())
}

pub(super) fn prune_frames(db: &Connection, check_budget: bool) -> Result<()> {
    db.execute(
        "DELETE FROM computer_frame_images
         WHERE NOT EXISTS(SELECT 1 FROM computer_call_frames WHERE image_id=computer_frame_images.id)",
        [],
    )?;
    if check_budget {
        // Duplicate screenshots count once. Keep them according to their newest reference.
        db.execute(
            "DELETE FROM computer_frame_images WHERE id IN (
                SELECT id FROM (
                    SELECT images.id,
                           sum(images.byte_count) OVER (ORDER BY latest.last_call DESC, images.id DESC) AS stored_bytes
                    FROM computer_frame_images images
                    JOIN (SELECT image_id,max(call_id) AS last_call
                          FROM computer_call_frames WHERE image_id IS NOT NULL GROUP BY image_id) latest
                    ON latest.image_id=images.id
                ) WHERE stored_bytes>?1
            )",
            [KEEP_FRAME_BYTES],
        )?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct ReplayTasks {
    tasks: Vec<Task>,
}

#[derive(Serialize)]
pub struct ReplayTask {
    task: Task,
    entries: Vec<Entry>,
}

#[derive(Serialize)]
struct Task {
    id: String,
    name: String,
    started_ms: i64,
    finished_ms: Option<i64>,
    call_count: i64,
    frame_count: i64,
    unavailable_frame_count: i64,
}

#[derive(Serialize)]
struct Entry {
    id: i64,
    action: Option<String>,
    started_ms: i64,
    finished_ms: Option<i64>,
    status: String,
    summary: String,
    frames: Vec<Frame>,
    unavailable_frame_count: i64,
}

#[derive(Serialize)]
struct Frame {
    url: String,
    width: Option<u32>,
    height: Option<u32>,
}

fn tasks(db: &Connection, id: Option<&str>) -> Result<Vec<Task>> {
    let mut stmt = db.prepare(&format!(
        "WITH frames AS (
            SELECT call_id, count(image_id) AS available, count(*)-count(image_id) AS unavailable
            FROM computer_call_frames GROUP BY call_id
         ), records AS (
            SELECT {TASK_ID} AS task_id, c.task, c.started_ms, c.finished_ms,
                   CASE WHEN c.task_id IS NULL AND trim(c.task)!='' THEN
                        (SELECT min(started_ms) FROM calls WHERE task_id IS NULL AND task=c.task)
                        ELSE t.first_ms END AS task_started_ms,
                   coalesce(f.available,0) AS available, coalesce(f.unavailable,0) AS unavailable
            FROM calls c LEFT JOIN frames f ON f.call_id=c.id LEFT JOIN tasks t ON t.id=c.task_id
            WHERE c.tool='computer_use'
         )
         SELECT task_id, CASE WHEN task_id='untracked' THEN 'Untracked' ELSE task END,
                min(min(coalesce(task_started_ms,started_ms),started_ms)),
                CASE WHEN count(*)=count(finished_ms) THEN max(finished_ms) END,
                count(*), sum(available), sum(unavailable)
         FROM records WHERE ?1 IS NULL OR task_id=?1 GROUP BY task_id
         ORDER BY max(coalesce(finished_ms,started_ms)) DESC, task_id",
    ))?;
    let rows = stmt.query_map([id], |r| {
        Ok(Task {
            id: r.get(0)?,
            name: r.get(1)?,
            started_ms: r.get(2)?,
            finished_ms: r.get(3)?,
            call_count: r.get(4)?,
            frame_count: r.get(5)?,
            unavailable_frame_count: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn replay_tasks(config: &Config) -> Result<ReplayTasks> {
    Ok(ReplayTasks { tasks: tasks(&db(config)?, None)? })
}

pub fn replay_task(config: &Config, id: &str) -> Result<Option<ReplayTask>> {
    let mut db = db(config)?;
    let tx = db.transaction()?;
    let Some(task) = tasks(&tx, Some(id))?.pop() else {
        return Ok(None);
    };
    let mut stmt = tx.prepare(&format!(
        "SELECT c.id,c.started_ms,c.finished_ms,c.status,c.summary,
                coalesce(c.computer_action, CASE WHEN json_valid(c.arguments) THEN
                    CASE WHEN json_type(c.arguments,'$.action')='text' THEN json_extract(c.arguments,'$.action')
                         WHEN json_type(c.arguments,'$.actions')='array' THEN 'batch' END
                END),
                f.frame_index,f.image_id,f.width,f.height
         FROM calls c LEFT JOIN computer_call_frames f ON f.call_id=c.id
         WHERE c.tool='computer_use' AND ({TASK_ID})=?1
         ORDER BY c.started_ms,c.id,f.frame_index",
    ))?;
    let mut rows = stmt.query([id])?;
    let mut entries: Vec<Entry> = Vec::new();
    while let Some(row) = rows.next()? {
        let call_id = row.get(0)?;
        if entries.last().is_none_or(|entry| entry.id != call_id) {
            entries.push(Entry {
                id: call_id,
                started_ms: row.get(1)?,
                finished_ms: row.get(2)?,
                status: row.get(3)?,
                summary: row.get(4)?,
                action: row.get(5)?,
                frames: Vec::new(),
                unavailable_frame_count: 0,
            });
        }
        if let Some(index) = row.get::<_, Option<i64>>(6)? {
            let entry = entries.last_mut().unwrap();
            if row.get::<_, Option<i64>>(7)?.is_some() {
                entry.frames.push(Frame {
                    url: format!("/api/v1/computer-replay/frames/{call_id}/{index}"),
                    width: row.get(8)?,
                    height: row.get(9)?,
                });
            } else {
                entry.unavailable_frame_count += 1;
            }
        }
    }
    Ok(Some(ReplayTask { task, entries }))
}

pub fn replay_frame(config: &Config, id: i64, index: i64) -> Result<Option<(&'static str, Vec<u8>)>> {
    let db = db(config)?;
    let image = db.query_row(
        "SELECT i.mime,i.data FROM computer_call_frames f
         JOIN computer_frame_images i ON i.id=f.image_id
         JOIN calls c ON c.id=f.call_id
         WHERE c.tool='computer_use' AND f.call_id=?1 AND f.frame_index=?2",
        [id, index],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
    ).optional()?;
    Ok(image.and_then(|(mime, data)| image_mime(&mime).map(|mime| (mime, data))))
}

//! Uploads in pieces, for the browser: a dropped connection costs one piece,
//! not the whole file.
//!
//!   POST   /uploads             start: name, size, type, and either `note`
//!                               (a note's code) or `expires`; `password`
//!                               when the browser isn't signed in
//!   PUT    /uploads/:id?offset= the next piece, at the offset the server has
//!   GET    /uploads/:id         how much has arrived, to carry on from there
//!   POST   /uploads/:id/finish  store it, as a one-piece upload is stored
//!   DELETE /uploads/:id         give up on it
//!
//! Who an upload is filed under is settled when it starts, as for the
//! one-request uploads; after that, the id (long and random) is what lets a
//! request add to it. Pieces go into a file on disk with the upload's details
//! beside it, so an upload outlives a restart of the server (a deploy) as
//! well as the browser's connection. Ones left unfinished for a day are
//! removed.

use axum::{
    body::Body,
    extract::{Path as AxPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt},
};

use super::{
    authenticate, expiry_choice, json_err, note_by_code, notify_files_changed, session, shortcode,
    store_spooled, AppState, At, Spooled, Uploader, LINK_UPLOAD_MAX_TOTAL,
};

/// How long an unfinished upload is kept, from its last piece.
const KEEP_UNFINISHED: Duration = Duration::from_secs(24 * 3600);
const ID_LEN: usize = 32;

/// Ids of uploads a request is adding to right now: one at a time each.
#[derive(Clone, Default)]
pub(super) struct Busy(Arc<Mutex<HashSet<String>>>);

struct BusyGuard(Busy, String);

impl Busy {
    fn take(&self, id: &str) -> Option<BusyGuard> {
        let mut set = self.0.lock().unwrap();
        set.insert(id.to_string())
            .then(|| BusyGuard(self.clone(), id.to_string()))
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().remove(&self.1);
    }
}

/// What is known of an upload from its start, kept beside its bytes.
#[derive(Serialize, Deserialize)]
struct Meta {
    name: String,
    size: i64,
    content_type: Option<String>,
    by: Option<i64>,
    label: String,
    note_link_id: Option<i64>,
    via_link: bool,
    expires_at: Option<At>,
}

/// Where unfinished uploads live: beside the disk cache when it's on, so a
/// finished one is kept there with a rename; else the temporary directory.
fn dir(st: &AppState) -> PathBuf {
    match &st.cfg.cache {
        Some(c) => c.dir.join("uploads-in-progress"),
        None => std::env::temp_dir().join("zigi-uploads-in-progress"),
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn part_path(st: &AppState, id: &str) -> PathBuf {
    dir(st).join(format!("{id}.part"))
}

fn meta_path(st: &AppState, id: &str) -> PathBuf {
    dir(st).join(format!("{id}.json"))
}

/// A finished upload's answer, kept for a day so that finishing it again --
/// the browser never heard the answer, its connection dropped -- answers the
/// same, rather than "gone" or a second copy.
fn done_path(st: &AppState, id: &str) -> PathBuf {
    dir(st).join(format!("{id}.done"))
}

async fn read_done(st: &AppState, id: &str) -> Option<serde_json::Value> {
    if !valid_id(id) {
        return None;
    }
    let bytes = tokio::fs::read(done_path(st, id)).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn read_meta(st: &AppState, id: &str) -> Option<Meta> {
    if !valid_id(id) {
        return None;
    }
    let bytes = tokio::fs::read(meta_path(st, id)).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn received(st: &AppState, id: &str) -> i64 {
    tokio::fs::metadata(part_path(st, id))
        .await
        .map(|m| m.len() as i64)
        .unwrap_or(0)
}

async fn remove(st: &AppState, id: &str) {
    let _ = tokio::fs::remove_file(part_path(st, id)).await;
    let _ = tokio::fs::remove_file(meta_path(st, id)).await;
    let _ = tokio::fs::remove_file(done_path(st, id)).await;
}

fn gone() -> Response {
    json_err(
        StatusCode::NOT_FOUND,
        "this upload is gone: finished, cancelled, or left too long. start it again.",
    )
}

/// Bytes uploaded into the note without a password so far.
async fn link_uploads_used(st: &AppState, note_link_id: i64) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(size_bytes), 0)::BIGINT FROM files
         WHERE note_link_id = $1 AND via_link",
    )
    .bind(note_link_id)
    .fetch_one(&st.pool)
    .await?)
}

const NOTE_FULL: &str =
    "too large: without a password, a note takes up to 500 MB of uploads in all";

#[derive(Deserialize)]
pub(super) struct StartBody {
    name: String,
    size: i64,
    #[serde(default, rename = "type")]
    content_type: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    expires: String,
    #[serde(default)]
    password: String,
}

pub(super) async fn start(
    State(st): State<AppState>,
    headers: HeaderMap,
    Json(b): Json<StartBody>,
) -> Response {
    let mut set_cookie = None;
    let res = start_inner(&st, &headers, b, &mut set_cookie).await;
    // A typed password signs the browser in, even if the upload then fails.
    session::with_cookie(res, set_cookie)
}

async fn start_inner(
    st: &AppState,
    headers: &HeaderMap,
    b: StartBody,
    set_cookie: &mut Option<String>,
) -> Response {
    if b.size < 0 {
        return json_err(StatusCode::BAD_REQUEST, "bad size");
    }
    let name = match b.name.trim() {
        "" => "file".to_string(),
        n => n.chars().take(255).collect(),
    };
    let auth = match authenticate(st, headers, &b.password).await {
        Ok(a) => a,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    if auth.is_none() && !b.password.is_empty() {
        return json_err(StatusCode::UNAUTHORIZED, "invalid password");
    }
    let meta = if b.note.is_empty() {
        // The front page's upload: a password's, with an expiry of its own.
        let Some(a) = auth else {
            return json_err(StatusCode::UNAUTHORIZED, "enter your password");
        };
        let expires_at = match expiry_choice(&b.expires) {
            Ok(at) => at,
            Err(m) => return json_err(StatusCode::BAD_REQUEST, m),
        };
        *set_cookie = a.set_cookie;
        Meta {
            name,
            size: b.size,
            content_type: None,
            by: Some(a.id),
            label: a.label,
            note_link_id: None,
            via_link: false,
            expires_at,
        }
    } else {
        // Into a note: as note_upload decides it.
        let note = match note_by_code(&st.pool, &b.note).await {
            Ok(Some(n)) => n,
            Ok(None) => return json_err(StatusCode::NOT_FOUND, "not found"),
            Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
        };
        if let Some(a) = auth {
            *set_cookie = a.set_cookie;
            Meta {
                name,
                size: b.size,
                content_type: None,
                by: Some(a.id),
                label: a.label,
                note_link_id: Some(note.link_id),
                via_link: false,
                expires_at: note.expires_at,
            }
        } else if note.open_uploads {
            let used = match link_uploads_used(st, note.link_id).await {
                Ok(u) => u,
                Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
            };
            if used + b.size > LINK_UPLOAD_MAX_TOTAL {
                return json_err(StatusCode::PAYLOAD_TOO_LARGE, NOTE_FULL);
            }
            Meta {
                name,
                size: b.size,
                content_type: None,
                by: note.owner,
                label: format!("{} (via {})", note.owner_label, b.note),
                note_link_id: Some(note.link_id),
                via_link: true,
                expires_at: note.expires_at,
            }
        } else {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "enter your zigi.zip password to upload here",
            );
        }
    };
    let meta = Meta {
        content_type: Some(b.content_type).filter(|t| !t.is_empty() && t.len() < 256),
        ..meta
    };

    let id = shortcode::generate(ID_LEN);
    if let Err(e) = tokio::fs::create_dir_all(dir(st)).await {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("upload dir: {e}"),
        );
    }
    let written = async {
        File::create(part_path(st, &id)).await?;
        tokio::fs::write(meta_path(st, &id), serde_json::to_vec(&meta)?).await?;
        anyhow::Ok(())
    };
    if let Err(e) = written.await {
        remove(st, &id).await;
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("start: {e}"));
    }
    Json(json!({ "id": id, "received": 0 })).into_response()
}

pub(super) async fn status(State(st): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    if let Some(done) = read_done(&st, &id).await {
        return Json(json!({ "received": done["size"], "size": done["size"], "done": true }))
            .into_response();
    }
    let Some(meta) = read_meta(&st, &id).await else {
        return gone();
    };
    Json(json!({ "received": received(&st, &id).await, "size": meta.size })).into_response()
}

#[derive(Deserialize)]
pub(super) struct PieceQuery {
    offset: i64,
}

/// Add a piece at `offset`, which must be where the upload has got to: a
/// piece sent again after a dropped connection is refused with how much did
/// arrive, rather than written twice.
pub(super) async fn piece(
    State(st): State<AppState>,
    AxPath(id): AxPath<String>,
    Query(q): Query<PieceQuery>,
    body: Body,
) -> Response {
    let Some(meta) = read_meta(&st, &id).await else {
        return gone();
    };
    let Some(_guard) = st.uploading.take(&id) else {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "busy", "received": received(&st, &id).await })),
        )
            .into_response();
    };
    let have = received(&st, &id).await;
    if q.offset != have {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "wrong offset", "received": have })),
        )
            .into_response();
    }
    let mut f = match OpenOptions::new()
        .append(true)
        .open(part_path(&st, &id))
        .await
    {
        Ok(f) => f,
        Err(_) => return gone(),
    };
    let mut stream = std::pin::pin!(body.into_data_stream());
    let mut at = have;
    // Whatever arrives is kept, even if the connection drops partway: the
    // browser asks how much did, and carries on from there.
    let outcome = loop {
        match stream.try_next().await {
            Ok(Some(chunk)) => {
                if at + chunk.len() as i64 > meta.size {
                    break Err(json_err(
                        StatusCode::BAD_REQUEST,
                        "more bytes than the upload's size",
                    ));
                }
                if let Err(e) = f.write_all(&chunk).await {
                    break Err(json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("write: {e}"),
                    ));
                }
                at += chunk.len() as i64;
            }
            Ok(None) => break Ok(()),
            Err(e) => break Err(json_err(StatusCode::BAD_REQUEST, format!("read: {e}"))),
        }
    };
    let _ = f.flush().await;
    if let Err(r) = outcome {
        return r;
    }
    Json(json!({ "received": at, "size": meta.size })).into_response()
}

/// Store a complete upload, as the one-request uploads store theirs.
pub(super) async fn finish(State(st): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    let Some(_guard) = st.uploading.take(&id) else {
        // Most likely, finishing it already: the browser asks again later.
        return json_err(StatusCode::CONFLICT, "busy");
    };
    if let Some(done) = read_done(&st, &id).await {
        return Json(done).into_response();
    }
    let Some(meta) = read_meta(&st, &id).await else {
        return gone();
    };
    let have = received(&st, &id).await;
    if have != meta.size {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "not all of it has arrived", "received": have })),
        )
            .into_response();
    }
    if meta.via_link {
        let used = match meta.note_link_id {
            Some(n) => match link_uploads_used(&st, n).await {
                Ok(u) => u,
                Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
            },
            None => 0,
        };
        if used + meta.size > LINK_UPLOAD_MAX_TOTAL {
            remove(&st, &id).await;
            return json_err(StatusCode::PAYLOAD_TOO_LARGE, NOTE_FULL);
        }
    }
    let content_hash = match hash_file(&part_path(&st, &id)).await {
        Ok(h) => h,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("hash: {e}")),
    };
    let s = Spooled {
        tmp: part_path(&st, &id),
        content_hash,
        size: meta.size,
        original_name: meta.name.clone(),
        content_type: meta.content_type.clone(),
    };
    let who = Uploader {
        by: meta.by,
        label: meta.label.clone(),
        note_link_id: meta.note_link_id,
        via_link: meta.via_link,
        expires_at: meta.expires_at,
    };
    // store_spooled moves the part file into the cache, or removes it.
    let stored = store_spooled(&st, s, &who).await;
    let code = match stored {
        Ok(c) => c,
        Err((status, msg)) => {
            remove(&st, &id).await;
            return json_err(status, msg);
        }
    };
    let url = format!("{}/{}", st.cfg.base_url.trim_end_matches('/'), code);
    let answer = json!({ "code": code, "url": url, "name": meta.name, "size": meta.size });
    let _ = tokio::fs::write(done_path(&st, &id), answer.to_string()).await;
    let _ = tokio::fs::remove_file(meta_path(&st, &id)).await;
    if let Some(n) = meta.note_link_id {
        notify_files_changed(&st, n).await;
    }
    Json(answer).into_response()
}

/// Drop an unfinished upload. A finished one stays: its file is kept, and
/// so is its answer, for a browser still asking.
pub(super) async fn cancel(State(st): State<AppState>, AxPath(id): AxPath<String>) -> Response {
    if read_meta(&st, &id).await.is_some() {
        let _guard = st.uploading.take(&id);
        let _ = tokio::fs::remove_file(part_path(&st, &id)).await;
        let _ = tokio::fs::remove_file(meta_path(&st, &id)).await;
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn hash_file(path: &PathBuf) -> std::io::Result<String> {
    let mut f = File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Remove what is left of uploads nobody has touched for a day: unfinished
/// ones, and finished ones' answers. Run with the expiry purge.
pub(super) async fn purge_unfinished(st: &AppState) {
    let Ok(mut rd) = tokio::fs::read_dir(dir(st)).await else {
        return;
    };
    let now = SystemTime::now();
    while let Ok(Some(ent)) = rd.next_entry().await {
        let name = ent.file_name().to_string_lossy().into_owned();
        let Some(id) = [".part", ".json", ".done"]
            .iter()
            .find_map(|s| name.strip_suffix(s))
        else {
            continue;
        };
        let old = ent
            .metadata()
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > KEEP_UNFINISHED);
        if old && st.uploading.take(id).is_some() {
            let _ = tokio::fs::remove_file(ent.path()).await;
            tracing::info!(file = %name, "removed what was left of an upload");
        }
    }
}

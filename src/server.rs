use anyhow::Result;
use axum::{
    body::Body,
    extract::{
        ws::WebSocketUpgrade, DefaultBodyLimit, Form, Multipart, Path as AxPath, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Json, Router,
};
use futures::{StreamExt, TryStreamExt};
#[allow(unused_imports)]
use percent_encoding;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{path::PathBuf, sync::Arc};
use tokio::{fs::File, io::AsyncWriteExt};
use tokio_util::io::ReaderStream;

use minijinja::context;

mod chunked;

use crate::{
    cache::DiskCache, config::Config, links, passwd, paste, session, shortcode, storage::Storage,
    templates, wordlist,
};

#[derive(Clone)]
struct AppState {
    cfg: Arc<Config>,
    pool: PgPool,
    pastes: paste::Registry,
    store: Storage,
    /// Local copies of recently uploaded and served files; None when off.
    cache: Option<DiskCache>,
    /// Uploads in pieces that a request is adding to right now.
    uploading: chunked::Busy,
}

pub async fn run(cfg: Config, pool: PgPool) -> Result<()> {
    crate::db::migrate(&pool).await?;
    let cache = match &cfg.cache {
        Some(c) => {
            let cache = DiskCache::open(c).await?;
            let u = cache.usage();
            tracing::info!(dir = %c.dir.display(), files = u.files, bytes = u.bytes, max_bytes = u.max_bytes, "disk cache on");
            Some(cache)
        }
        None => None,
    };
    let state = AppState {
        cache,
        store: Storage::new(&cfg.r2),
        cfg: Arc::new(cfg.clone()),
        pool,
        pastes: paste::Registry::default(),
        uploading: chunked::Busy::default(),
    };
    tokio::spawn(purge_expired(state.clone()));
    let app = Router::new()
        .route("/", get(root))
        .route("/docs", get(docs))
        .route(
            "/file",
            get(to_front)
                .post(upload)
                .layer(DefaultBodyLimit::disable()),
        )
        .route("/uploaded", get(uploaded))
        .route("/uploads", axum::routing::post(chunked::start))
        .route(
            "/uploads/:id",
            get(chunked::status)
                .put(chunked::piece)
                .delete(chunked::cancel)
                .layer(DefaultBodyLimit::disable()),
        )
        .route("/uploads/:id/finish", axum::routing::post(chunked::finish))
        .route("/code", get(to_front).post(create_paste))
        .route(
            "/api/files",
            axum::routing::post(api_upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/files/:name",
            axum::routing::put(api_put).layer(DefaultBodyLimit::disable()),
        )
        .route("/admin", get(admin_login).post(admin_view))
        .route("/admin/delete", axum::routing::post(admin_delete))
        .route("/admin/more", axum::routing::post(admin_more))
        .route("/admin/cache/clear", axum::routing::post(admin_cache_clear))
        .route(
            "/admin/sessions/end-all",
            axum::routing::post(admin_sessions_end_all),
        )
        .route("/admin/passwd/add", axum::routing::post(admin_passwd_add))
        .route(
            "/admin/passwd/revoke",
            axum::routing::post(admin_passwd_revoke),
        )
        .route(
            "/admin/passwd/set-admin",
            axum::routing::post(admin_passwd_set_admin),
        )
        .route(
            "/admin/passwd/rotate",
            axum::routing::post(admin_passwd_rotate),
        )
        .route("/signin", get(to_front).post(sign_in))
        .route("/signout", axum::routing::post(sign_out))
        .route("/my", get(my_view).post(my_post))
        .route("/my/delete", axum::routing::post(my_delete))
        .route("/my/expire", axum::routing::post(my_expire))
        .route("/url", get(to_front).post(shorten))
        .route("/:code", get(dispatch_code))
        .route("/:code/ws", get(paste_ws))
        .route(
            "/:code/files",
            get(note_files)
                .post(note_upload)
                .layer(DefaultBodyLimit::disable()),
        )
        .route("/:code/settings", axum::routing::post(note_settings))
        .route("/:code/files/delete", axum::routing::post(note_file_delete))
        .route("/:code/delete", axum::routing::post(note_delete))
        .route("/:code/:rest", get(dispatch_code_with_rest))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
    tracing::info!("zigi listening on {}", cfg.listen);
    axum::serve(listener, app).await?;
    Ok(())
}

async fn root(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let signed_in = match session::current(&st.pool, &headers).await {
        Ok(s) => s.map(|s| s.label),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    front(StatusCode::OK, context! { signed_in => signed_in })
}

#[derive(Deserialize)]
struct SignInForm {
    #[serde(default)]
    password: String,
}

/// Just sign in: the front page's button beside the password box.
async fn sign_in(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<SignInForm>,
) -> Response {
    match authenticate(&st, &headers, &form.password).await {
        Ok(Some(a)) => session::with_cookie(Redirect::to("/").into_response(), a.set_cookie),
        Ok(None) => front_unauthorized(!form.password.is_empty()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    }
}

async fn sign_out(State(st): State<AppState>, headers: HeaderMap) -> Response {
    match session::end(&st.pool, &headers, st.secure_cookies()).await {
        Ok(c) => session::with_cookie(Redirect::to("/").into_response(), Some(c)),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("sign out: {e}")),
    }
}

/// Whose request this is. A typed password wins, and signs the browser in
/// (`set_cookie`) so it isn't needed again; with none, the session cookie
/// decides.
struct Auth {
    id: i64,
    label: String,
    is_admin: bool,
    set_cookie: Option<String>,
}

async fn authenticate(
    st: &AppState,
    headers: &HeaderMap,
    password: &str,
) -> anyhow::Result<Option<Auth>> {
    if password.is_empty() {
        return Ok(session::current(&st.pool, headers).await?.map(|s| Auth {
            id: s.id,
            label: s.label,
            is_admin: s.is_admin,
            set_cookie: None,
        }));
    }
    let Some((id, label)) = passwd::verify_password(&st.pool, password).await? else {
        return Ok(None);
    };
    let is_admin: bool = sqlx::query_scalar("SELECT is_admin FROM passwords WHERE id = $1")
        .bind(id)
        .fetch_one(&st.pool)
        .await?;
    let set_cookie = Some(session::create(&st.pool, id, st.secure_cookies()).await?);
    Ok(Some(Auth {
        id,
        label,
        is_admin,
        set_cookie,
    }))
}

impl AppState {
    fn secure_cookies(&self) -> bool {
        self.cfg.base_url.starts_with("https://")
    }
}

/// The old per-action pages are all on the front page now.
async fn to_front() -> Redirect {
    Redirect::to("/")
}

/// Render the front page. `extra` may carry `error`, `signed_in` (the label
/// the browser is signed in as), a `result_*` block, or `mine`.
fn front(status: StatusCode, extra: minijinja::Value) -> Response {
    (
        status,
        Html(templates::render(
            "index.html",
            context! { title => "zigi.zip", ..extra },
        )),
    )
        .into_response()
}

fn front_error(status: StatusCode, msg: &str) -> Response {
    front(status, context! { error => msg })
}

/// The front page's answer to a password that didn't match, or a session
/// that has ended.
fn front_unauthorized(typed: bool) -> Response {
    let msg = if typed {
        "invalid password"
    } else {
        "enter your password"
    };
    front_error(StatusCode::UNAUTHORIZED, msg)
}

async fn admin_login() -> Html<String> {
    Html(templates::render(
        "admin_login.html",
        context! { title => "zigi.zip · admin", error => "" },
    ))
}

#[derive(Deserialize)]
struct AdminForm {
    password: String,
    /// Filters the file list by filename, code or uploader.
    #[serde(default)]
    q: String,
}

async fn admin_view(State(st): State<AppState>, Form(form): Form<AdminForm>) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => {
            return Html(templates::render(
                "admin_login.html",
                context! { title => "zigi.zip · admin", error => "invalid admin password" },
            ))
            .into_response();
        }
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    render_admin_search(&st, &form.password, &admin_label, None, &form.q).await
}

#[derive(Deserialize)]
struct AdminDeleteForm {
    password: String,
    code: String,
    #[serde(default)]
    q: String,
}

async fn admin_delete(State(st): State<AppState>, Form(form): Form<AdminDeleteForm>) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => {
            return Html(templates::render(
                "admin_login.html",
                context! { title => "zigi.zip · admin", error => "invalid admin password" },
            ))
            .into_response();
        }
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let msg = match delete_link(&st, &form.code).await {
        Ok(m) => m,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("delete: {e}")),
    };
    render_admin_search(&st, &form.password, &admin_label, Some(msg), &form.q).await
}

async fn admin_cache_clear(State(st): State<AppState>, Form(form): Form<AdminForm>) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => return admin_invalid_response(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let msg = match &st.cache {
        Some(cache) => {
            let (files, bytes) = cache.clear().await;
            format!("cleared the disk cache: {files} files, {}", mb(bytes))
        }
        None => "the disk cache is off".to_string(),
    };
    render_admin(&st, &form.password, &admin_label, Some(msg)).await
}

async fn admin_sessions_end_all(
    State(st): State<AppState>,
    Form(form): Form<AdminForm>,
) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => return admin_invalid_response(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let flash = match session::end_all(&st.pool).await {
        Ok(n) => format!("ended {n} sessions: every browser is signed out"),
        Err(e) => format!("ending sessions failed: {e}"),
    };
    render_admin(&st, &form.password, &admin_label, Some(flash)).await
}

/// Bytes as megabytes with one decimal, for the admin page.
fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Delete the link with `code` and — for file links — remove the R2 object
/// only when no other links still reference that `object_key`.
/// Delete a link, and for a note, the files in it: they expire with it, so
/// they go when it is deleted too.
async fn delete_link(st: &AppState, code: &str) -> anyhow::Result<String> {
    let files: Vec<String> = sqlx::query_scalar(
        "SELECT fl.short_code
         FROM links l
         JOIN files f ON f.note_link_id = l.id
         JOIN links fl ON fl.id = f.link_id
         WHERE l.short_code = $1 AND l.kind = $2",
    )
    .bind(code)
    .bind(links::KIND_CODE)
    .fetch_all(&st.pool)
    .await?;
    for file in &files {
        delete_one_link(st, file).await?;
    }
    let msg = delete_one_link(st, code).await?;
    Ok(match files.len() {
        0 => msg,
        1 => format!("{msg} and the file in it"),
        n => format!("{msg} and the {n} files in it"),
    })
}

async fn delete_one_link(st: &AppState, code: &str) -> anyhow::Result<String> {
    let link: Option<(i64, String)> =
        sqlx::query_as("SELECT id, kind FROM links WHERE short_code = $1")
            .bind(code)
            .fetch_optional(&st.pool)
            .await?;
    let Some((link_id, kind)) = link else {
        return Ok(format!("{code}: not found"));
    };
    let object_key: Option<String> = if kind == links::KIND_FILE {
        sqlx::query_scalar("SELECT object_key FROM files WHERE link_id = $1")
            .bind(link_id)
            .fetch_optional(&st.pool)
            .await?
    } else {
        None
    };
    sqlx::query("DELETE FROM links WHERE id = $1")
        .bind(link_id)
        .execute(&st.pool)
        .await?;
    if kind == links::KIND_CODE {
        // Anyone with the note open is told it went, rather than editing on.
        st.pastes.close(link_id).await;
    }
    if let Some(key) = object_key {
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM files WHERE object_key = $1")
            .bind(&key)
            .fetch_one(&st.pool)
            .await?;
        if remaining == 0 {
            if let Some(cache) = &st.cache {
                cache.remove(&key).await;
            }
            if let Err(e) = st.store.delete(&key).await {
                // The row is already gone; a stray object is cheaper than a
                // failed admin action, so log it rather than erroring out.
                tracing::warn!(key = %key, ?e, "failed to delete object from R2");
            }
        }
    }
    Ok(format!("deleted {code}"))
}

#[derive(Deserialize)]
struct AdminPasswdAddForm {
    password: String,
    label: String,
    new_password: String,
    #[serde(default)]
    generate: Option<String>,
    #[serde(default)]
    is_admin: Option<String>,
}

async fn admin_passwd_add(
    State(st): State<AppState>,
    Form(form): Form<AdminPasswdAddForm>,
) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => return admin_invalid_response(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let label = form.label.trim();
    if label.is_empty() {
        return render_admin(
            &st,
            &form.password,
            &admin_label,
            Some("label required".into()),
        )
        .await;
    }
    let generated = form.generate.is_some();
    let new_pw = if generated {
        wordlist::two_word()
    } else if form.new_password.is_empty() {
        return render_admin(
            &st,
            &form.password,
            &admin_label,
            Some("password required (or tick generate)".into()),
        )
        .await;
    } else {
        form.new_password.clone()
    };
    if let Err(e) = passwd::add(&st.pool, label, &new_pw).await {
        return render_admin(
            &st,
            &form.password,
            &admin_label,
            Some(format!("add failed: {e}")),
        )
        .await;
    }
    if form.is_admin.is_some() {
        if let Err(e) = passwd::set_admin(&st.pool, label, true).await {
            return render_admin(
                &st,
                &form.password,
                &admin_label,
                Some(format!("added '{label}' but promote failed: {e}")),
            )
            .await;
        }
    }
    let flash = if generated {
        format!("added '{label}' — generated password: {new_pw}")
    } else {
        format!("added '{label}'")
    };
    render_admin(&st, &form.password, &admin_label, Some(flash)).await
}

#[derive(Deserialize)]
struct AdminPasswdLabelForm {
    password: String,
    label: String,
}

async fn admin_passwd_revoke(
    State(st): State<AppState>,
    Form(form): Form<AdminPasswdLabelForm>,
) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => return admin_invalid_response(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let flash = match passwd::revoke(&st.pool, &form.label).await {
        Ok(()) => format!("revoked '{}'", form.label),
        Err(e) => format!("revoke failed: {e}"),
    };
    render_admin(&st, &form.password, &admin_label, Some(flash)).await
}

#[derive(Deserialize)]
struct AdminPasswdSetAdminForm {
    password: String,
    label: String,
    is_admin: String,
}

async fn admin_passwd_set_admin(
    State(st): State<AppState>,
    Form(form): Form<AdminPasswdSetAdminForm>,
) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => return admin_invalid_response(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let want_admin = form.is_admin == "true";
    let flash = match passwd::set_admin(&st.pool, &form.label, want_admin).await {
        Ok(()) => format!(
            "{} '{}'",
            if want_admin { "promoted" } else { "demoted" },
            form.label
        ),
        Err(e) => format!("update failed: {e}"),
    };
    render_admin(&st, &form.password, &admin_label, Some(flash)).await
}

#[derive(Deserialize)]
struct AdminPasswdRotateForm {
    password: String,
    label: String,
    new_password: String,
    #[serde(default)]
    generate: Option<String>,
}

async fn admin_passwd_rotate(
    State(st): State<AppState>,
    Form(form): Form<AdminPasswdRotateForm>,
) -> Response {
    let admin_label = match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some((_, l))) => l,
        Ok(None) => return admin_invalid_response(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let label = form.label.trim();
    if label.is_empty() {
        return render_admin(
            &st,
            &form.password,
            &admin_label,
            Some("label required".into()),
        )
        .await;
    }
    let generated = form.generate.is_some();
    let new_pw = if generated {
        wordlist::two_word()
    } else if form.new_password.is_empty() {
        return render_admin(
            &st,
            &form.password,
            &admin_label,
            Some("new password required (or tick generate)".into()),
        )
        .await;
    } else {
        form.new_password.clone()
    };
    if let Err(e) = passwd::rotate(&st.pool, label, &new_pw).await {
        return render_admin(
            &st,
            &form.password,
            &admin_label,
            Some(format!("rotate failed: {e}")),
        )
        .await;
    }
    // If the admin rotated their own password, keep the page functional by
    // echoing the new plaintext into subsequent hidden form fields.
    let echo_password = if label == admin_label {
        new_pw.clone()
    } else {
        form.password.clone()
    };
    let flash = if generated {
        format!("rotated '{label}' — new password: {new_pw}")
    } else {
        format!("rotated '{label}'")
    };
    render_admin(&st, &echo_password, &admin_label, Some(flash)).await
}

fn admin_invalid_response() -> Response {
    Html(templates::render(
        "admin_login.html",
        context! { title => "zigi.zip · admin", error => "invalid admin password" },
    ))
    .into_response()
}

/// Rows per list on the admin page, and per "more" fetch as it scrolls.
const ADMIN_PAGE: i64 = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdminList {
    Files,
    Notes,
    Links,
}

impl AdminList {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "files" => Some(Self::Files),
            "notes" => Some(Self::Notes),
            "links" => Some(Self::Links),
            _ => None,
        }
    }
}

/// One page of an admin list: its rows, how many there are in all (matching
/// the search, for files), and where the next page starts if there is one.
struct AdminPage {
    rows: Vec<minijinja::Value>,
    total: i64,
    next: Option<i64>,
}

impl AdminPage {
    fn ctx(&self) -> minijinja::Value {
        context! { rows => self.rows.clone(), total => self.total, next => self.next }
    }
}

/// `ADMIN_PAGE` rows of one admin list from `offset`, newest first. The
/// search narrows only the files.
async fn admin_list(
    pool: &PgPool,
    list: AdminList,
    q: &str,
    offset: i64,
) -> anyhow::Result<AdminPage> {
    let offset = offset.max(0);
    let (rows, total): (Vec<minijinja::Value>, i64) = match list {
        AdminList::Files => {
            let filter = format!(
                "({} OR strpos(lower(f.created_by_label), lower($1)) > 0)",
                file_match(1)
            );
            let total: i64 = sqlx::query_scalar(&format!(
                "SELECT COUNT(*) FROM files f JOIN links l ON l.id = f.link_id WHERE {filter}"
            ))
            .bind(q)
            .fetch_one(pool)
            .await?;
            let rows: Vec<(String, String, i64, At, String)> = sqlx::query_as(&format!(
                "SELECT l.short_code, f.original_name, f.size_bytes, f.uploaded_at, f.created_by_label
                 FROM files f JOIN links l ON l.id = f.link_id
                 WHERE {filter}
                 ORDER BY f.uploaded_at DESC, f.link_id DESC
                 LIMIT $2 OFFSET $3"
            ))
            .bind(q)
            .bind(ADMIN_PAGE)
            .bind(offset)
            .fetch_all(pool)
            .await?;
            let rows = rows
                .into_iter()
                .map(|(code, name, size, at, by)| {
                    context! {
                        code => code, original_name => name, size_bytes => size,
                        uploaded_at => at.to_rfc3339(), created_by_label => by,
                    }
                })
                .collect();
            (rows, total)
        }
        AdminList::Notes => {
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pastes")
                .fetch_one(pool)
                .await?;
            let rows: Vec<(String, At, String)> = sqlx::query_as(
                "SELECT l.short_code, p.updated_at, p.created_by_label
                 FROM pastes p JOIN links l ON l.id = p.link_id
                 ORDER BY p.updated_at DESC, p.link_id DESC
                 LIMIT $1 OFFSET $2",
            )
            .bind(ADMIN_PAGE)
            .bind(offset)
            .fetch_all(pool)
            .await?;
            let rows = rows
                .into_iter()
                .map(|(code, at, by)| {
                    context! { code => code, updated_at => at.to_rfc3339(), created_by_label => by }
                })
                .collect();
            (rows, total)
        }
        AdminList::Links => {
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM short_links")
                .fetch_one(pool)
                .await?;
            let rows: Vec<(String, String, At, String)> = sqlx::query_as(
                "SELECT l.short_code, sl.destination_url, sl.created_at, sl.created_by_label
                 FROM short_links sl JOIN links l ON l.id = sl.link_id
                 ORDER BY sl.created_at DESC, sl.link_id DESC
                 LIMIT $1 OFFSET $2",
            )
            .bind(ADMIN_PAGE)
            .bind(offset)
            .fetch_all(pool)
            .await?;
            let rows = rows
                .into_iter()
                .map(|(code, dest, at, by)| {
                    context! {
                        code => code, destination_url => dest,
                        created_at => at.to_rfc3339(), created_by_label => by,
                    }
                })
                .collect();
            (rows, total)
        }
    };
    let end = offset + rows.len() as i64;
    Ok(AdminPage {
        rows,
        total,
        next: (end < total).then_some(end),
    })
}

#[derive(Deserialize)]
struct AdminMoreForm {
    password: String,
    list: String,
    #[serde(default)]
    offset: i64,
    #[serde(default)]
    q: String,
}

/// The admin page's infinite scroll: the next rows of one list, as HTML
/// table rows, and where the page after starts.
async fn admin_more(State(st): State<AppState>, Form(form): Form<AdminMoreForm>) -> Response {
    match passwd::verify_admin(&st.pool, &form.password).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_err(StatusCode::UNAUTHORIZED, "invalid admin password"),
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    }
    let Some(list) = AdminList::parse(&form.list) else {
        return json_err(StatusCode::BAD_REQUEST, "unknown list");
    };
    let q = q_trimmed(Some(&form.q));
    let page = match admin_list(&st.pool, list, &q, form.offset).await {
        Ok(p) => p,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("list: {e}")),
    };
    let html = templates::render(
        "admin_more.html",
        context! { list => form.list, rows => page.rows, password => form.password, q => q },
    );
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "html": html, "next": page.next })),
    )
        .into_response()
}

async fn render_admin(
    st: &AppState,
    password: &str,
    admin_label: &str,
    flash: Option<String>,
) -> Response {
    render_admin_search(st, password, admin_label, flash, "").await
}

/// The admin page, its file list narrowed to those whose filename, code or
/// uploader holds `q`.
async fn render_admin_search(
    st: &AppState,
    password: &str,
    admin_label: &str,
    flash: Option<String>,
    q: &str,
) -> Response {
    let q = q_trimmed(Some(q));
    let mut lists = Vec::new();
    for list in [AdminList::Files, AdminList::Notes, AdminList::Links] {
        match admin_list(&st.pool, list, &q, 0).await {
            Ok(v) => lists.push(v),
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("lists: {e}")),
        }
    }
    let [files, pastes, short_links]: [AdminPage; 3] = lists.try_into().ok().unwrap();
    let files_total: i64 = if q.is_empty() {
        files.total
    } else {
        match sqlx::query_scalar("SELECT COUNT(*) FROM files")
            .fetch_one(&st.pool)
            .await
        {
            Ok(n) => n,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("files: {e}")),
        }
    };

    let passwords: Vec<(
        String,
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
        bool,
    )> = match sqlx::query_as(
        "SELECT label, created_at, revoked_at, is_admin FROM passwords ORDER BY created_at DESC",
    )
    .fetch_all(&st.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("passwords: {e}")),
    };
    let sessions = match session::count(&st.pool).await {
        Ok(n) => n,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("sessions: {e}")),
    };
    let passwords_ctx: Vec<_> = passwords
        .into_iter()
        .map(|(label, created, revoked, admin)| {
            context! {
                label => label,
                created_at => created.to_rfc3339(),
                revoked_at => revoked.map(|d| d.to_rfc3339()),
                is_admin => admin,
                active => revoked.is_none(),
            }
        })
        .collect();

    Html(templates::render(
        "admin_view.html",
        context! {
            title => "zigi.zip · admin",
            admin_label => admin_label,
            password => password,
            flash => flash.unwrap_or_default(),
            files => files.ctx(),
            files_total => files_total,
            q => q,
            pastes => pastes.ctx(),
            short_links => short_links.ctx(),
            passwords => passwords_ctx,
            sessions => sessions,
            cache => st.cache.as_ref().map(|c| {
                let u = c.usage();
                context! {
                    files => u.files,
                    used_mb => format!("{:.1}", u.bytes as f64 / (1024.0 * 1024.0)),
                    max_mb => u.max_bytes / (1024 * 1024),
                }
            }),
        },
    ))
    .into_response()
}

#[derive(Deserialize)]
struct PasteForm {
    #[serde(default)]
    password: String,
    /// When the note (and the files put in it) stop working: never, 1h, 1d,
    /// 7d or 30d. The front page's one choice, shared with its uploads.
    #[serde(default, alias = "note_expires")]
    expires: String,
}

async fn create_paste(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<PasteForm>,
) -> Response {
    let auth = match authenticate(&st, &headers, &form.password).await {
        Ok(Some(a)) => a,
        Ok(None) => return front_unauthorized(!form.password.is_empty()),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")).into_response(),
    };
    let (pw_id, pw_label) = (auth.id, auth.label);
    let expires_at = match expiry_choice(&form.expires) {
        Ok(at) => at,
        Err(m) => {
            let page = front(
                StatusCode::BAD_REQUEST,
                context! { error => m, signed_in => pw_label },
            );
            return session::with_cookie(page, auth.set_cookie);
        }
    };

    let (link_id, code) = match links::allocate_until(&st.pool, links::KIND_CODE, expires_at).await
    {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("alloc: {e}")).into_response()
        }
    };

    let init = Vec::<u8>::new();
    if let Err(e) = sqlx::query(
        "INSERT INTO pastes (link_id, doc_state, created_by, created_by_label) VALUES ($1, $2, $3, $4)",
    )
    .bind(link_id)
    .bind(&init)
    .bind(pw_id)
    .bind(&pw_label)
    .execute(&st.pool)
    .await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("insert: {e}")).into_response();
    }

    session::with_cookie(
        Redirect::to(&format!("/{}", code)).into_response(),
        auth.set_cookie,
    )
}

/// `?download` on a file's link: always save it, never show it in the
/// browser.
#[derive(Deserialize, Default)]
struct FileQuery {
    download: Option<String>,
}

async fn dispatch_code(
    State(st): State<AppState>,
    AxPath(code): AxPath<String>,
    Query(q): Query<FileQuery>,
) -> Response {
    match links::lookup(&st.pool, &code).await {
        Ok(Some((link_id, kind))) => match kind.as_str() {
            "file" => serve_file(&st, link_id, q.download.is_some()).await,
            "code" => serve_paste_editor(&st, &code).await,
            "url" => serve_redirect(&st, link_id).await,
            _ => (StatusCode::NOT_FOUND, "unknown kind").into_response(),
        },
        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn dispatch_code_with_rest(
    State(st): State<AppState>,
    AxPath((code, _rest)): AxPath<(String, String)>,
    Query(q): Query<FileQuery>,
) -> Response {
    match links::lookup(&st.pool, &code).await {
        Ok(Some((link_id, kind))) if kind == "file" => {
            serve_file(&st, link_id, q.download.is_some()).await
        }
        Ok(Some((_, kind))) if kind == "code" => serve_paste_editor(&st, &code).await,
        Ok(Some((link_id, kind))) if kind == "url" => serve_redirect(&st, link_id).await,
        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// A file: shown in the browser when it can be, or, with `download` (and
/// always for one that came in through a note's link), saved.
async fn serve_file(st: &AppState, link_id: i64, download: bool) -> Response {
    let row: Option<(String, String, Option<String>, i64, bool)> = match sqlx::query_as(
        "SELECT original_name, object_key, content_type, size_bytes, via_link FROM files WHERE link_id = $1",
    )
    .bind(link_id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")).into_response(),
    };
    let Some((original_name, object_key, content_type, size, via_link)) = row else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let body = match file_body(st, &object_key, size).await {
        Ok(b) => b,
        Err(res) => return res,
    };
    // Files that came in through a note's link without a password are only
    // ever downloads: never rendered here, so an anonymous upload can't put a
    // page (say, a fake password form) on this domain.
    let ct = if via_link {
        "application/octet-stream".to_string()
    } else {
        content_type.unwrap_or_else(|| {
            mime_guess::from_path(&original_name)
                .first_or_octet_stream()
                .to_string()
        })
    };
    let encoded =
        percent_encoding::utf8_percent_encode(&original_name, percent_encoding::NON_ALPHANUMERIC)
            .to_string();
    let disposition = if via_link || download {
        "attachment"
    } else {
        "inline"
    };
    let disp = format!("{disposition}; filename*=UTF-8''{}", encoded);
    let mut res = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ct)
        .header(header::CONTENT_LENGTH, size)
        .header(header::CONTENT_DISPOSITION, disp);
    if via_link {
        res = res.header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    }
    res.body(body).unwrap()
}

/// A file's bytes: from the disk cache when it has them, else from R2 --
/// keeping a copy in the cache as they stream past, for the next request.
async fn file_body(st: &AppState, key: &str, size: i64) -> Result<Body, Response> {
    if let Some(cache) = &st.cache {
        if let Some(f) = cache.get(key).await {
            return Ok(Body::from_stream(ReaderStream::new(f)));
        }
    }
    let object = match st.store.get(key).await {
        Ok(Some(b)) => b,
        Ok(None) => return Err((StatusCode::NOT_FOUND, "file missing in storage").into_response()),
        Err(e) => {
            tracing::error!(key = %key, ?e, "R2 get failed");
            return Err((StatusCode::BAD_GATEWAY, "storage unavailable").into_response());
        }
    };
    let stream = ReaderStream::new(object.into_async_read());
    let fill = match &st.cache {
        Some(c) => c.start_fill(key, size.max(0) as u64).await,
        None => None,
    };
    let Some(fill) = fill else {
        return Ok(Body::from_stream(stream));
    };
    // Copy each chunk into the cache on its way out. The copy is kept once
    // every byte has passed (checked against the hash); if the client goes
    // away first, the stream is dropped and so is the partial copy.
    let teed = futures::stream::unfold((stream, Some(fill)), |(mut stream, mut fill)| async move {
        match stream.next().await {
            Some(Ok(chunk)) => {
                if let Some(f) = fill.as_mut() {
                    if f.write(&chunk).await.is_err() {
                        fill = None;
                    }
                }
                // Finish as soon as the last byte is in: with a known
                // Content-Length the server may stop polling right after it.
                if fill.as_ref().is_some_and(|f| f.complete()) {
                    if let Some(f) = fill.take() {
                        f.finish().await;
                    }
                }
                Some((Ok::<_, std::io::Error>(chunk), (stream, fill)))
            }
            Some(Err(e)) => Some((Err(e), (stream, None))),
            None => {
                if let Some(f) = fill {
                    f.finish().await;
                }
                None
            }
        }
    });
    Ok(Body::from_stream(teed))
}

async fn serve_paste_editor(st: &AppState, code: &str) -> Response {
    let base = st.cfg.base_url.trim_end_matches('/');
    let url = format!("{}/{}", base, code);
    let code_json = serde_json::to_string(code).unwrap_or_else(|_| "\"\"".into());
    Html(templates::render(
        "editor.html",
        context! { code => code, url => url, code_json => code_json },
    ))
    .into_response()
}

async fn paste_ws(
    State(st): State<AppState>,
    AxPath(code): AxPath<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let (link_id, kind) = match links::lookup(&st.pool, &code).await {
        Ok(Some(v)) => v,
        _ => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    if kind != "code" {
        return (StatusCode::NOT_FOUND, "not a code doc").into_response();
    }
    let doc = match st.pastes.get_or_load(&st.pool, link_id).await {
        Ok(d) => d,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("load: {e}")).into_response(),
    };
    // No cap on Yjs message/frame size — documents can grow arbitrarily.
    ws.max_message_size(usize::MAX)
        .max_frame_size(usize::MAX)
        .on_upgrade(move |socket| paste::handle_ws(socket, doc))
}

async fn serve_redirect(st: &AppState, link_id: i64) -> Response {
    let dest: Option<String> =
        sqlx::query_scalar("SELECT destination_url FROM short_links WHERE link_id = $1")
            .bind(link_id)
            .fetch_optional(&st.pool)
            .await
            .unwrap_or(None);
    match dest {
        Some(url) => Redirect::to(&url).into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

#[derive(Deserialize)]
struct MyForm {
    #[serde(default)]
    password: String,
}

/// The front page's "my stuff" button: sign in if a password came with it,
/// then go to /my, so the page can be refreshed and bookmarked.
async fn my_post(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<MyForm>,
) -> Response {
    match authenticate(&st, &headers, &form.password).await {
        Ok(Some(a)) => session::with_cookie(Redirect::to("/my").into_response(), a.set_cookie),
        Ok(None) => front_unauthorized(!form.password.is_empty()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    }
}

#[derive(Deserialize)]
struct MyQuery {
    // Kept as text so a mangled page number falls back to page 1.
    page: Option<String>,
    /// Set after a delete, to say what went.
    deleted: Option<String>,
    /// Set after an expiry is changed, to say whose.
    expiry: Option<String>,
    /// Filters the list by code, filename or destination.
    q: Option<String>,
}

/// Rows per page on /my.
const MY_PAGE: i64 = 25;

/// What's filed under the signed-in password: files, notes and short links
/// in one list, newest first, a page at a time, so the page stays short
/// however much there is.
async fn my_view(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<MyQuery>,
) -> Response {
    let me = match session::current(&st.pool, &headers).await {
        Ok(Some(m)) => m,
        Ok(None) => return front_error(StatusCode::UNAUTHORIZED, "sign in to see your stuff"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let page = q
        .page
        .and_then(|p| p.parse::<i64>().ok())
        .unwrap_or(1)
        .max(1);
    let search = q_trimmed(q.q.as_deref());
    match my_stuff(&st.pool, me.id, page, &search).await {
        Ok(mine) => front(
            StatusCode::OK,
            context! { signed_in => me.label, mine => mine, deleted => q.deleted, expiry => q.expiry },
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("my stuff: {e}")),
    }
}

#[derive(Deserialize)]
struct MyDeleteForm {
    code: String,
    #[serde(default)]
    page: String,
    #[serde(default)]
    q: String,
}

/// Delete one of the signed-in user's own files, notes or short links, then
/// go back to the same page (and search) of /my.
async fn my_delete(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<MyDeleteForm>,
) -> Response {
    let me = match session::current(&st.pool, &headers).await {
        Ok(Some(m)) => m,
        Ok(None) => return front_error(StatusCode::UNAUTHORIZED, "sign in to delete things"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    // Only what's filed under this password; for a file, also the note it
    // shows up in, so that note's open editors can drop it from their list.
    let owned: Option<(i64, Option<i64>)> = match sqlx::query_as(
        "SELECT l.id, f.note_link_id
         FROM links l LEFT JOIN files f ON f.link_id = l.id
         WHERE l.short_code = $1 AND (
           f.uploaded_by = $2
           OR EXISTS (SELECT 1 FROM pastes p WHERE p.link_id = l.id AND p.created_by = $2)
           OR EXISTS (SELECT 1 FROM short_links s WHERE s.link_id = l.id AND s.created_by = $2))",
    )
    .bind(&form.code)
    .bind(me.id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    let Some((_, note_link_id)) = owned else {
        return front_error(StatusCode::NOT_FOUND, "nothing of yours with that code");
    };
    if let Err(e) = delete_link(&st, &form.code).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("delete: {e}"));
    }
    if let Some(note) = note_link_id {
        notify_files_changed(&st, note).await;
    }
    let page = form.page.parse::<i64>().unwrap_or(1).max(1);
    // The code is from our own alphabet, but encode it anyway: it goes in a URL.
    let deleted =
        percent_encoding::utf8_percent_encode(&form.code, percent_encoding::NON_ALPHANUMERIC);
    let q = q_param(&form.q);
    Redirect::to(&format!("/my?page={page}{q}&deleted={deleted}")).into_response()
}

#[derive(Deserialize)]
struct MyExpireForm {
    code: String,
    /// 1h, 1d, 7d, 30d (as the API's `expires`), or never.
    expires: String,
    #[serde(default)]
    page: String,
    #[serde(default)]
    q: String,
}

/// Change when one of the signed-in user's files, notes or short links stops working,
/// then go back to the same page (and search) of /my. A note's files go with it; a file
/// in a note can't be set apart from it.
async fn my_expire(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<MyExpireForm>,
) -> Response {
    let me = match session::current(&st.pool, &headers).await {
        Ok(Some(m)) => m,
        Ok(None) => return front_error(StatusCode::UNAUTHORIZED, "sign in to change that"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let expires_at = match expiry_choice(&form.expires) {
        Ok(at) => at,
        Err(m) => return front_error(StatusCode::BAD_REQUEST, &m),
    };
    // Its link, its kind, and for a file, the note it is in.
    let found: Option<(i64, String, Option<String>)> = match sqlx::query_as(
        "SELECT l.id, l.kind, nl.short_code
         FROM links l
         LEFT JOIN files f ON f.link_id = l.id
         LEFT JOIN pastes p ON p.link_id = l.id
         LEFT JOIN short_links s ON s.link_id = l.id
         LEFT JOIN links nl ON nl.id = f.note_link_id
         WHERE l.short_code = $1
           AND (f.uploaded_by = $2 OR p.created_by = $2 OR s.created_by = $2)
           AND (l.expires_at IS NULL OR l.expires_at > now())",
    )
    .bind(&form.code)
    .bind(me.id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    let Some((link_id, kind, note)) = found else {
        return front_error(StatusCode::NOT_FOUND, "nothing of yours with that code");
    };
    let set = match note {
        Some(note) => {
            let msg = format!(
                "{} expires with its note, {note}: change it there",
                form.code
            );
            return front_error(StatusCode::CONFLICT, &msg);
        }
        None if kind == links::KIND_CODE => {
            links::set_note_expiry(&st.pool, link_id, expires_at).await
        }
        None => links::set_expiry(&st.pool, link_id, expires_at).await,
    };
    if let Err(e) = set {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("expiry: {e}"));
    }
    let page = form.page.parse::<i64>().unwrap_or(1).max(1);
    let code =
        percent_encoding::utf8_percent_encode(&form.code, percent_encoding::NON_ALPHANUMERIC);
    let q = q_param(&form.q);
    Redirect::to(&format!("/my?page={page}{q}&expiry={code}")).into_response()
}

type At = chrono::DateTime<chrono::Utc>;

/// A search box's text, trimmed and capped so a pasted essay can't make a
/// slow query; empty when there's no search.
fn q_trimmed(q: Option<&str>) -> String {
    q.unwrap_or("").trim().chars().take(200).collect()
}

/// `&q=…` for a URL back to a searched page, or nothing when there's no search.
fn q_param(q: &str) -> String {
    let q = q_trimmed(Some(q));
    if q.is_empty() {
        String::new()
    } else {
        let enc = percent_encoding::utf8_percent_encode(&q, percent_encoding::NON_ALPHANUMERIC);
        format!("&q={enc}")
    }
}

/// SQL matching a file by filename or code, case-insensitively, against the
/// text in `$n`; an empty search matches every file. `strpos` rather than
/// LIKE, so `%` and `_` in a search are just characters.
fn file_match(n: u8) -> String {
    format!(
        "(strpos(lower(f.original_name), lower(${n})) > 0
          OR strpos(lower(l.short_code), lower(${n})) > 0)"
    )
}

/// Everything live under one password, as one table: each file, note and
/// short link with its kind, code, when it was made (`at`, what the list
/// is ordered by) and what each kind's row shows. `$1` is the password.
const MINE_CTE: &str = "WITH mine AS (
   SELECT 'file' AS kind, l.id, l.short_code AS code, f.uploaded_at AS at,
          f.original_name AS name, f.size_bytes AS size, nl.short_code AS note,
          f.via_link, l.expires_at, 0::BIGINT AS files, NULL::TIMESTAMPTZ AS updated
   FROM files f
   JOIN links l ON l.id = f.link_id
   LEFT JOIN links nl ON nl.id = f.note_link_id
   WHERE f.uploaded_by = $1 AND (l.expires_at IS NULL OR l.expires_at > now())
 UNION ALL
   SELECT 'note', l.id, l.short_code, l.created_at, NULL, NULL, NULL, false, l.expires_at,
          (SELECT COUNT(*) FROM files f WHERE f.note_link_id = p.link_id), p.updated_at
   FROM pastes p JOIN links l ON l.id = p.link_id
   WHERE p.created_by = $1 AND (l.expires_at IS NULL OR l.expires_at > now())
 UNION ALL
   SELECT 'link', l.id, l.short_code, sl.created_at, sl.destination_url, NULL, NULL, false,
          l.expires_at, 0, NULL
   FROM short_links sl JOIN links l ON l.id = sl.link_id
   WHERE sl.created_by = $1 AND (l.expires_at IS NULL OR l.expires_at > now())
)";

/// SQL matching a row of `mine` by code, or a file's name or a short link's
/// destination, case-insensitively, against `$2`; an empty search matches
/// everything. `strpos` rather than LIKE, so `%` and `_` are just characters.
const MINE_MATCH: &str = "(strpos(lower(code), lower($2)) > 0
   OR strpos(lower(COALESCE(name, '')), lower($2)) > 0)";

async fn my_stuff(
    pool: &PgPool,
    pw_id: i64,
    page: i64,
    q: &str,
) -> anyhow::Result<minijinja::Value> {
    let (n_files, files_bytes, n_notes, n_links): (i64, i64, i64, i64) = sqlx::query_as(&format!(
        "{MINE_CTE}
         SELECT COUNT(*) FILTER (WHERE kind = 'file'),
                COALESCE(SUM(size) FILTER (WHERE kind = 'file'), 0)::BIGINT,
                COUNT(*) FILTER (WHERE kind = 'note'),
                COUNT(*) FILTER (WHERE kind = 'link')
         FROM mine"
    ))
    .bind(pw_id)
    .fetch_one(pool)
    .await?;
    let all = n_files + n_notes + n_links;
    // Rows matching the search; all of them when there is none.
    let total: i64 = if q.is_empty() {
        all
    } else {
        sqlx::query_scalar(&format!(
            "{MINE_CTE} SELECT COUNT(*) FROM mine WHERE {MINE_MATCH}"
        ))
        .bind(pw_id)
        .bind(q)
        .fetch_one(pool)
        .await?
    };
    let pages = ((total + MY_PAGE - 1) / MY_PAGE).max(1);
    let page = page.min(pages);
    let offset = (page - 1) * MY_PAGE;

    type Row = (
        String,
        String,
        At,
        Option<String>,
        Option<i64>,
        Option<String>,
        bool,
        Option<At>,
        i64,
        Option<At>,
    );
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "{MINE_CTE}
         SELECT kind, code, at, name, size, note, via_link, expires_at, files, updated
         FROM mine WHERE {MINE_MATCH}
         ORDER BY at DESC, id DESC
         LIMIT $3 OFFSET $4"
    ))
    .bind(pw_id)
    .bind(q)
    .bind(MY_PAGE)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let rows: Vec<minijinja::Value> = rows
        .into_iter()
        .map(
            |(kind, code, at, name, size, note, via_link, expires, files, updated)| {
                context! {
                    kind => kind, code => code, at => when(at), name => name,
                    size => size.map(human_size), note => note, via_link => via_link,
                    expires => expires.map(when), files => files, updated => updated.map(when),
                }
            },
        )
        .collect();

    Ok(context! {
        rows => rows,
        counts => context! { all => all, files => n_files, notes => n_notes, links => n_links },
        files_total => human_size(files_bytes),
        q => q,
        q_param => q_param(q),
        page => page,
        pages => pages,
        first => if total == 0 { 0 } else { offset + 1 },
        last => (offset + MY_PAGE).min(total),
        total => total,
    })
}

/// A size for people: "512 B", "3 KB", "1.4 MB", "2.1 GB".
fn human_size(bytes: i64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    if b >= K * K * K {
        format!("{:.1} GB", b / (K * K * K))
    } else if b >= K * K {
        format!("{:.1} MB", b / (K * K))
    } else if b >= K {
        format!("{} KB", (b / K).round())
    } else {
        format!("{bytes} B")
    }
}

/// A timestamp for the page: `iso` for the browser to show in local time,
/// `text` (UTC) for when it doesn't.
fn when(at: At) -> minijinja::Value {
    context! { iso => at.to_rfc3339(), text => at.format("%Y-%m-%d %H:%M UTC").to_string() }
}

#[derive(Deserialize)]
struct ShortenForm {
    #[serde(default)]
    password: String,
    url: String,
    /// When the short link stops working, as the front page's shared choice.
    #[serde(default)]
    expires: String,
}

async fn shorten(
    State(st): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<ShortenForm>,
) -> Response {
    // Sign in first, so a typo'd URL doesn't cost the password too.
    let auth = match authenticate(&st, &headers, &form.password).await {
        Ok(Some(a)) => a,
        Ok(None) => return front_unauthorized(!form.password.is_empty()),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let url = form.url.trim().to_string();
    let bad = if url.is_empty() {
        Some("enter a URL to shorten")
    } else if !url.starts_with("http://") && !url.starts_with("https://") {
        Some("url must start with http:// or https://")
    } else {
        None
    };
    if let Some(msg) = bad {
        let page = front(
            StatusCode::BAD_REQUEST,
            context! { error => msg, signed_in => auth.label },
        );
        return session::with_cookie(page, auth.set_cookie);
    }
    let expires_at = match expiry_choice(&form.expires) {
        Ok(at) => at,
        Err(m) => {
            let page = front(
                StatusCode::BAD_REQUEST,
                context! { error => m, signed_in => auth.label },
            );
            return session::with_cookie(page, auth.set_cookie);
        }
    };
    let (pw_id, pw_label) = (auth.id, auth.label.clone());

    let (link_id, code) = match links::allocate_until(&st.pool, links::KIND_URL, expires_at).await {
        Ok(v) => v,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("alloc: {e}")),
    };

    if let Err(e) = sqlx::query(
        "INSERT INTO short_links (link_id, destination_url, created_by, created_by_label) VALUES ($1, $2, $3, $4)",
    )
    .bind(link_id)
    .bind(&url)
    .bind(pw_id)
    .bind(&pw_label)
    .execute(&st.pool)
    .await
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("insert: {e}"));
    }

    let short_url = format!("{}/{}", st.cfg.base_url.trim_end_matches('/'), code);
    let qr_svg = qr_svg(&short_url).unwrap_or_default();
    let page = front(
        StatusCode::OK,
        context! {
            signed_in => auth.label,
            result_kind => "short link",
            result_url => short_url,
            result_destination => url,
            qr_svg => qr_svg,
            result_code => code,
            result_expires => expires_at.map(when),
        },
    );
    session::with_cookie(page, auth.set_cookie)
}

// ---------- file upload ----------

/// A multipart file field, written out to a temp file.
struct Spooled {
    tmp: PathBuf,
    content_hash: String,
    size: i64,
    original_name: String,
    content_type: Option<String>,
}

enum SpoolError {
    /// The field ran past `cap` bytes; the temp file is already gone.
    TooLarge,
    Io(String),
}

/// Where to spool an upload: into the disk cache's directory when it's on,
/// so keeping the file afterwards is a rename; else the system's temporary
/// directory, which also clears out any that a crash leaves behind.
fn spool_path(st: &AppState) -> PathBuf {
    match &st.cache {
        Some(c) => c.spool_path(),
        None => std::env::temp_dir().join(format!("zigi-upload-{}", shortcode::generate(12))),
    }
}

/// Spool a file field to `tmp`: we need the whole body to know its SHA-256
/// (the object key) and its length before R2 will take it. The temp file never
/// outlives the request. With `cap`, stops as soon as the body passes that
/// many bytes.
async fn spool(
    field: &mut axum::extract::multipart::Field<'_>,
    tmp: PathBuf,
    cap: Option<i64>,
) -> std::result::Result<Spooled, SpoolError> {
    let original_name = field
        .file_name()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "file".into());
    let content_type = field.content_type().map(|s| s.to_string());
    spool_stream(field, tmp, cap, original_name, content_type).await
}

/// Spool any stream of bytes -- a multipart field, or a request's whole
/// body -- as `spool` does.
async fn spool_stream<S, E>(
    stream: S,
    tmp: PathBuf,
    cap: Option<i64>,
    original_name: String,
    content_type: Option<String>,
) -> std::result::Result<Spooled, SpoolError>
where
    S: futures::Stream<Item = std::result::Result<axum::body::Bytes, E>>,
    E: std::fmt::Display,
{
    let mut field = std::pin::pin!(stream);
    let mut f = File::create(&tmp)
        .await
        .map_err(|e| SpoolError::Io(format!("create tmp: {e}")))?;
    let mut hasher = Sha256::new();
    let mut size: i64 = 0;
    loop {
        let chunk = match field.try_next().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(SpoolError::Io(format!("read: {e}")));
            }
        };
        size += chunk.len() as i64;
        if cap.is_some_and(|c| size > c) {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SpoolError::TooLarge);
        }
        hasher.update(&chunk);
        if let Err(e) = f.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(SpoolError::Io(format!("write: {e}")));
        }
    }
    if let Err(e) = f.flush().await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(SpoolError::Io(format!("flush: {e}")));
    }
    Ok(Spooled {
        tmp,
        content_hash: hex::encode(hasher.finalize()),
        size,
        original_name,
        content_type,
    })
}

/// Who a stored file is filed under.
struct Uploader {
    by: Option<i64>,
    label: String,
    /// Set for files added through a note's link without a password.
    note_link_id: Option<i64>,
    via_link: bool,
    /// When the file's link stops working: the API's uploads, by default.
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Move a spooled file into R2 and give it a link. Returns its short code.
/// The temp file is kept in the disk cache when that's on, else removed.
async fn store_spooled(
    st: &AppState,
    s: Spooled,
    who: &Uploader,
) -> std::result::Result<String, (StatusCode, String)> {
    // Content-addressed storage: the object key is the hash, so identical
    // content always lands at the same key and dedup is a property of the
    // key space. put_file_if_absent skips the transfer on a dedup hit.
    let stored = st
        .store
        .put_file_if_absent(&s.content_hash, &s.tmp, s.content_type.as_deref())
        .await;
    match (&stored, &st.cache) {
        // Just uploaded, so likely about to be fetched: keep a local copy.
        (Ok(_), Some(cache)) => cache.adopt(&s.content_hash, &s.tmp).await,
        _ => {
            let _ = tokio::fs::remove_file(&s.tmp).await;
        }
    }
    let fresh_object = match stored {
        Ok(fresh) => fresh,
        Err(e) => {
            tracing::error!(key = %s.content_hash, ?e, "R2 upload failed");
            return Err((StatusCode::BAD_GATEWAY, "storage upload failed".into()));
        }
    };

    let (link_id, code) = links::allocate_until(&st.pool, links::KIND_FILE, who.expires_at)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("alloc: {e}")))?;

    let insert = sqlx::query(
        "INSERT INTO files (link_id, original_name, object_key, content_type, size_bytes,
                            uploaded_by, created_by_label, content_hash, note_link_id, via_link)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(link_id)
    .bind(&s.original_name)
    .bind(&s.content_hash)
    .bind(s.content_type.as_deref())
    .bind(s.size)
    .bind(who.by)
    .bind(&who.label)
    .bind(&s.content_hash)
    .bind(who.note_link_id)
    .bind(who.via_link)
    .execute(&st.pool)
    .await;
    if let Err(e) = insert {
        if fresh_object {
            let _ = st.store.delete(&s.content_hash).await;
            if let Some(cache) = &st.cache {
                cache.remove(&s.content_hash).await;
            }
        }
        return Err((StatusCode::INTERNAL_SERVER_ERROR, format!("db insert: {e}")));
    }
    Ok(code)
}

/// When a link chosen on a form (or in "my stuff") stops working: never, or
/// after one of `parse_expiry`'s lengths. A form that doesn't say gets the
/// API's default, a day, as every new link does unless told otherwise.
fn expiry_choice(v: &str) -> std::result::Result<Option<At>, String> {
    let secs = match v.trim() {
        "never" => return Ok(None),
        "" => API_EXPIRY_DEFAULT,
        v => parse_expiry(Some(v))?,
    };
    Ok(Some(chrono::Utc::now() + chrono::Duration::seconds(secs)))
}

/// The front page's upload without script: one or more files in one form.
/// (With script, the page uploads each in pieces, chunked.rs, and then
/// shows them with `uploaded`.)
async fn upload(State(st): State<AppState>, headers: HeaderMap, mut mp: Multipart) -> Response {
    let mut password = String::new();
    let mut expires = String::new();
    let mut spooled: Vec<Spooled> = Vec::new();

    while let Ok(Some(mut field)) = mp.next_field().await {
        match field.name().unwrap_or("") {
            "password" => password = field.text().await.unwrap_or_default(),
            "expires" => expires = field.text().await.unwrap_or_default(),
            "file" => {
                // A form with no file chosen still sends an empty, nameless part.
                if field.file_name().unwrap_or("").is_empty() {
                    continue;
                }
                match spool(&mut field, spool_path(&st), None).await {
                    Ok(s) => spooled.push(s),
                    Err(SpoolError::Io(m)) => {
                        discard_all(&spooled).await;
                        return err(StatusCode::INTERNAL_SERVER_ERROR, m);
                    }
                    Err(SpoolError::TooLarge) => unreachable!("no cap"),
                }
            }
            _ => {}
        }
    }

    let auth = match authenticate(&st, &headers, &password).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            discard_all(&spooled).await;
            return front_unauthorized(!password.is_empty());
        }
        Err(e) => {
            discard_all(&spooled).await;
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}"));
        }
    };
    if spooled.is_empty() {
        let page = front(
            StatusCode::BAD_REQUEST,
            context! { error => "choose a file to upload", signed_in => auth.label },
        );
        return session::with_cookie(page, auth.set_cookie);
    }

    let expires_at = match expiry_choice(&expires) {
        Ok(at) => at,
        Err(m) => {
            discard_all(&spooled).await;
            let page = front(
                StatusCode::BAD_REQUEST,
                context! { error => m, signed_in => auth.label },
            );
            return session::with_cookie(page, auth.set_cookie);
        }
    };
    let who = Uploader {
        by: Some(auth.id),
        label: auth.label.clone(),
        note_link_id: None,
        via_link: false,
        expires_at,
    };
    let mut codes = Vec::new();
    let mut failed = None;
    let mut rest = spooled.into_iter();
    for s in rest.by_ref() {
        match store_spooled(&st, s, &who).await {
            Ok(c) => codes.push(c),
            Err((_, msg)) => {
                failed = Some(msg);
                break;
            }
        }
    }
    for s in rest {
        let _ = tokio::fs::remove_file(&s.tmp).await;
    }
    let page = uploaded_page(&st, auth.id, &auth.label, &codes, failed.as_deref()).await;
    session::with_cookie(page, auth.set_cookie)
}

async fn discard_all(spooled: &[Spooled]) {
    for s in spooled {
        let _ = tokio::fs::remove_file(&s.tmp).await;
    }
}

#[derive(Deserialize)]
struct UploadedQuery {
    /// Short codes, comma-separated, in the order they were uploaded.
    #[serde(default)]
    codes: String,
    /// Why the batch stopped short, if it did.
    #[serde(default)]
    error: String,
}

/// The front page with the links of files just uploaded, after the page
/// uploaded them in pieces. Shows only the signed-in browser's own files.
async fn uploaded(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<UploadedQuery>,
) -> Response {
    let me = match session::current(&st.pool, &headers).await {
        Ok(Some(m)) => m,
        Ok(None) => return Redirect::to("/").into_response(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let codes: Vec<String> = q
        .codes
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .take(200)
        .map(String::from)
        .collect();
    let error = q.error.trim();
    uploaded_page(
        &st,
        me.id,
        &me.label,
        &codes,
        (!error.is_empty()).then_some(error),
    )
    .await
}

/// The front page listing these uploads of `by`'s, in this order, each with
/// its link, name and expiry; with a QR code when there is just one.
async fn uploaded_page(
    st: &AppState,
    by: i64,
    label: &str,
    codes: &[String],
    error: Option<&str>,
) -> Response {
    type Row = (String, String, i64, Option<At>);
    let rows: Vec<Row> = match sqlx::query_as(
        "SELECT l.short_code, f.original_name, f.size_bytes, l.expires_at
         FROM files f JOIN links l ON l.id = f.link_id
         WHERE l.short_code = ANY($1) AND f.uploaded_by = $2",
    )
    .bind(codes)
    .bind(by)
    .fetch_all(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    let base = st.cfg.base_url.trim_end_matches('/');
    let uploads: Vec<_> = codes
        .iter()
        .filter_map(|c| rows.iter().find(|r| &r.0 == c))
        .map(|(code, name, size, expires)| {
            context! {
                code => code, url => format!("{base}/{code}"), name => name,
                size => human_size(*size), expires => expires.map(when),
            }
        })
        .collect();
    let qr = match uploads.as_slice() {
        [one] => one
            .get_attr("url")
            .ok()
            .and_then(|u| u.as_str().and_then(qr_svg)),
        _ => None,
    };
    let all_links = uploads
        .iter()
        .filter_map(|u| u.get_attr("url").ok().map(|v| v.to_string()))
        .collect::<Vec<_>>()
        .join("\n");
    front(
        if uploads.is_empty() && error.is_some() {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::OK
        },
        context! {
            signed_in => label, uploads => uploads, all_links => all_links,
            qr_svg => qr, error => error,
        },
    )
}

async fn discard(s: &Option<Spooled>) {
    if let Some(s) = s {
        let _ = tokio::fs::remove_file(&s.tmp).await;
    }
}

// ---------- files in a note ----------

/// Cap on everything uploaded through a note's link without a password into
/// one note. Single files have no cap of their own beyond what's left of it.
const LINK_UPLOAD_MAX_TOTAL: i64 = 500 * 1024 * 1024;

struct Note {
    link_id: i64,
    owner: Option<i64>,
    owner_label: String,
    open_uploads: bool,
    /// When it stops working, and the files in it with it.
    expires_at: Option<At>,
}

/// The note with this code, unless it is past its expiry.
async fn note_by_code(pool: &PgPool, code: &str) -> anyhow::Result<Option<Note>> {
    type Row = (i64, Option<i64>, String, bool, Option<At>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT p.link_id, p.created_by, p.created_by_label, p.open_uploads, l.expires_at
         FROM pastes p JOIN links l ON l.id = p.link_id
         WHERE l.short_code = $1 AND l.kind = 'code'
           AND (l.expires_at IS NULL OR l.expires_at > now())",
    )
    .bind(code)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(link_id, owner, owner_label, open_uploads, expires_at)| Note {
            link_id,
            owner,
            owner_label,
            open_uploads,
            expires_at,
        },
    ))
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

/// Tell the note's open editors to reload its file list.
async fn notify_files_changed(st: &AppState, note_link_id: i64) {
    if let Some(doc) = st.pastes.get_loaded(note_link_id).await {
        doc.bump_files_rev();
    }
}

async fn note_files(
    State(st): State<AppState>,
    AxPath(code): AxPath<String>,
    Query(q): Query<FileQuery>,
    headers: HeaderMap,
) -> Response {
    let note = match note_by_code(&st.pool, &code).await {
        Ok(Some(n)) => n,
        // Not a note: this is a file link with a name after it, as before.
        Ok(None) => return dispatch_code(State(st), AxPath(code), Query(q)).await,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    type Row = (
        String,
        String,
        i64,
        chrono::DateTime<chrono::Utc>,
        Option<i64>,
    );
    let files: Vec<Row> = match sqlx::query_as(
        "SELECT l.short_code, f.original_name, f.size_bytes, f.uploaded_at, f.uploaded_by
         FROM files f JOIN links l ON l.id = f.link_id
         WHERE f.note_link_id = $1 AND (l.expires_at IS NULL OR l.expires_at > now())
         ORDER BY f.uploaded_at",
    )
    .bind(note.link_id)
    .fetch_all(&st.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("files: {e}")),
    };
    // Lets the page skip the password box for a signed-in browser, and show
    // owner settings as usable for its owner (or an admin).
    let me = match session::current(&st.pool, &headers).await {
        Ok(m) => m,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let can_manage = me
        .as_ref()
        .is_some_and(|m| note.owner == Some(m.id) || m.is_admin);
    let can_delete_note = may_delete_note(note.owner, me.as_ref().map(|m| m.id));
    let files: Vec<_> = files
        .into_iter()
        .map(|(code, name, size, at, by)| {
            // Its uploader can delete it too, as can whoever manages the note.
            let can_delete = can_manage || (by.is_some() && by == me.as_ref().map(|m| m.id));
            json!({
                "code": code, "name": name, "size": size,
                "uploaded_at": at.to_rfc3339(), "can_delete": can_delete,
            })
        })
        .collect();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "signed_in": me.map(|m| m.label),
            "can_manage": can_manage,
            "can_delete_note": can_delete_note,
            "open_uploads": note.open_uploads,
            "expires_at": note.expires_at.map(|t| t.to_rfc3339()),
            "files": files,
        })),
    )
        .into_response()
}

/// Upload one file into a note. With a valid password, or signed in, the file
/// is filed under that password, as on the front page. Otherwise the note's
/// owner must have opened uploads to link holders; the file is then filed
/// under the owner, capped in size, and only ever served as a download.
async fn note_upload(
    State(st): State<AppState>,
    AxPath(code): AxPath<String>,
    headers: HeaderMap,
    mp: Multipart,
) -> Response {
    let mut set_cookie = None;
    let res = note_upload_inner(&st, &code, &headers, mp, &mut set_cookie).await;
    // A typed password signs the browser in, even if the upload then fails.
    session::with_cookie(res, set_cookie)
}

async fn note_upload_inner(
    st: &AppState,
    code: &str,
    headers: &HeaderMap,
    mut mp: Multipart,
    set_cookie: &mut Option<String>,
) -> Response {
    let note = match note_by_code(&st.pool, code).await {
        Ok(Some(n)) => n,
        Ok(None) => return json_err(StatusCode::NOT_FOUND, "not found"),
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };

    let mut password = String::new();
    while let Ok(Some(mut field)) = mp.next_field().await {
        match field.name().unwrap_or("") {
            // The page sends the password ahead of the file, so we know whose
            // upload this is (and its cap) before taking any bytes.
            "password" => password = field.text().await.unwrap_or_default(),
            "file" => {
                let auth = match authenticate(st, headers, &password).await {
                    Ok(a) => a,
                    Err(e) => {
                        return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}"))
                    }
                };
                let who = if let Some(a) = auth {
                    *set_cookie = a.set_cookie;
                    Uploader {
                        by: Some(a.id),
                        label: a.label,
                        note_link_id: Some(note.link_id),
                        via_link: false,
                        expires_at: note.expires_at,
                    }
                } else if !password.is_empty() {
                    return json_err(StatusCode::UNAUTHORIZED, "invalid password");
                } else if note.open_uploads {
                    Uploader {
                        by: note.owner,
                        label: format!("{} (via {})", note.owner_label, code),
                        note_link_id: Some(note.link_id),
                        via_link: true,
                        expires_at: note.expires_at,
                    }
                } else {
                    return json_err(
                        StatusCode::UNAUTHORIZED,
                        "enter your zigi.zip password to upload here",
                    );
                };

                let cap = if who.via_link {
                    let used: i64 = match sqlx::query_scalar(
                        "SELECT COALESCE(SUM(size_bytes), 0)::BIGINT FROM files
                         WHERE note_link_id = $1 AND via_link",
                    )
                    .bind(note.link_id)
                    .fetch_one(&st.pool)
                    .await
                    {
                        Ok(v) => v,
                        Err(e) => {
                            return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}"))
                        }
                    };
                    let left = LINK_UPLOAD_MAX_TOTAL - used;
                    if left <= 0 {
                        return json_err(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "this note is full for uploads without a password (500 MB)",
                        );
                    }
                    Some(left)
                } else {
                    None
                };

                let s = match spool(&mut field, spool_path(st), cap).await {
                    Ok(s) => s,
                    Err(SpoolError::TooLarge) => {
                        return json_err(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "too large: without a password, a note takes up to 500 MB of uploads in all",
                        )
                    }
                    Err(SpoolError::Io(m)) => {
                        return json_err(StatusCode::INTERNAL_SERVER_ERROR, m)
                    }
                };
                let (name, size) = (s.original_name.clone(), s.size);
                let file_code = match store_spooled(st, s, &who).await {
                    Ok(c) => c,
                    Err((status, msg)) => return json_err(status, msg),
                };
                notify_files_changed(st, note.link_id).await;
                let url = format!("{}/{}", st.cfg.base_url.trim_end_matches('/'), file_code);
                return Json(json!({ "code": file_code, "url": url, "name": name, "size": size }))
                    .into_response();
            }
            _ => {}
        }
    }
    json_err(StatusCode::BAD_REQUEST, "choose a file to upload")
}

#[derive(Deserialize)]
struct NoteSettingsForm {
    #[serde(default)]
    password: String,
    /// "true" or "false"; left out, unchanged.
    #[serde(default)]
    open_uploads: Option<String>,
    /// When the note and its files stop working (never, 1h, 1d, 7d, 30d);
    /// left out, unchanged.
    #[serde(default)]
    expires: Option<String>,
}

/// Owner-only: open or close uploads without a password, and change when the
/// note and its files expire. An admin works too.
async fn note_settings(
    State(st): State<AppState>,
    AxPath(code): AxPath<String>,
    headers: HeaderMap,
    Form(form): Form<NoteSettingsForm>,
) -> Response {
    let note = match note_by_code(&st.pool, &code).await {
        Ok(Some(n)) => n,
        Ok(None) => return json_err(StatusCode::NOT_FOUND, "not found"),
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    let auth = match authenticate(&st, &headers, &form.password).await {
        Ok(Some(a)) => a,
        Ok(None) if form.password.is_empty() => {
            return json_err(StatusCode::UNAUTHORIZED, "enter the owner's password")
        }
        Ok(None) => return json_err(StatusCode::UNAUTHORIZED, "invalid password"),
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    if note.owner != Some(auth.id) && !auth.is_admin {
        return session::with_cookie(
            json_err(
                StatusCode::FORBIDDEN,
                "only the note's owner can change this",
            ),
            auth.set_cookie,
        );
    }
    let set_cookie = auth.set_cookie;
    let mut open = note.open_uploads;
    if let Some(v) = &form.open_uploads {
        open = v == "true";
        if let Err(e) = sqlx::query("UPDATE pastes SET open_uploads = $1 WHERE link_id = $2")
            .bind(open)
            .bind(note.link_id)
            .execute(&st.pool)
            .await
        {
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("update: {e}"));
        }
    }
    let mut expires_at = note.expires_at;
    if let Some(v) = &form.expires {
        expires_at = match expiry_choice(v) {
            Ok(at) => at,
            Err(m) => {
                return session::with_cookie(json_err(StatusCode::BAD_REQUEST, m), set_cookie)
            }
        };
        if let Err(e) = links::set_note_expiry(&st.pool, note.link_id, expires_at).await {
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("expiry: {e}"));
        }
    }
    notify_files_changed(&st, note.link_id).await;
    session::with_cookie(
        Json(json!({
            "open_uploads": open,
            "expires_at": expires_at.map(|t| t.to_rfc3339()),
        }))
        .into_response(),
        set_cookie,
    )
}

#[derive(Deserialize)]
struct NoteFileDeleteForm {
    #[serde(default)]
    password: String,
    /// The file's own short code.
    file: String,
}

/// Delete one file from a note. Its uploader can, and so can the note's owner
/// or an admin; files uploaded through the link without a password are filed
/// under the owner, so only the owner (or an admin) can delete those.
async fn note_file_delete(
    State(st): State<AppState>,
    AxPath(code): AxPath<String>,
    headers: HeaderMap,
    Form(form): Form<NoteFileDeleteForm>,
) -> Response {
    let note = match note_by_code(&st.pool, &code).await {
        Ok(Some(n)) => n,
        Ok(None) => return json_err(StatusCode::NOT_FOUND, "not found"),
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    let auth = match authenticate(&st, &headers, &form.password).await {
        Ok(Some(a)) => a,
        Ok(None) if form.password.is_empty() => {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "enter your password to delete files",
            )
        }
        Ok(None) => return json_err(StatusCode::UNAUTHORIZED, "invalid password"),
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let set_cookie = auth.set_cookie.clone();
    let reply = |r: Response| session::with_cookie(r, set_cookie.clone());
    let uploader: Option<Option<i64>> = match sqlx::query_scalar(
        "SELECT f.uploaded_by FROM files f JOIN links l ON l.id = f.link_id
         WHERE l.short_code = $1 AND f.note_link_id = $2",
    )
    .bind(&form.file)
    .bind(note.link_id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return reply(json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("db: {e}"),
            ))
        }
    };
    let Some(uploader) = uploader else {
        return reply(json_err(StatusCode::NOT_FOUND, "no such file in this note"));
    };
    let allowed = auth.is_admin || note.owner == Some(auth.id) || uploader == Some(auth.id);
    if !allowed {
        return reply(json_err(
            StatusCode::FORBIDDEN,
            "only whoever uploaded it, or the note's owner, can delete this file",
        ));
    }
    if let Err(e) = delete_one_link(&st, &form.file).await {
        return reply(json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("delete: {e}"),
        ));
    }
    notify_files_changed(&st, note.link_id).await;
    reply(Json(json!({ "deleted": form.file })).into_response())
}

/// Whether `me` may delete a note from its editor: only its owner, signed in.
/// A note made without a password has no owner, so nobody can, there.
fn may_delete_note(owner: Option<i64>, me: Option<i64>) -> bool {
    owner.is_some() && owner == me
}

/// Owner-only: delete the note and the files in it, as "my stuff" does. Open
/// editors are disconnected with word that it went; the deleter is told where
/// to go next.
async fn note_delete(
    State(st): State<AppState>,
    AxPath(code): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    let note = match note_by_code(&st.pool, &code).await {
        Ok(Some(n)) => n,
        Ok(None) => return json_err(StatusCode::NOT_FOUND, "not found"),
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
    };
    let me = match session::current(&st.pool, &headers).await {
        Ok(m) => m,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let Some(me) = me else {
        return json_err(StatusCode::UNAUTHORIZED, "sign in to delete this note");
    };
    if !may_delete_note(note.owner, Some(me.id)) {
        return json_err(StatusCode::FORBIDDEN, "only the note's owner can delete it");
    }
    let msg = match delete_link(&st, &code).await {
        Ok(m) => m,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("delete: {e}")),
    };
    let deleted = percent_encoding::utf8_percent_encode(&code, percent_encoding::NON_ALPHANUMERIC);
    Json(json!({ "deleted": msg, "to": format!("/my?deleted={deleted}") })).into_response()
}

fn qr_svg(url: &str) -> Option<String> {
    let qr = qrcode::QrCode::new(url).ok()?;
    Some(
        qr.render::<qrcode::render::svg::Color>()
            .quiet_zone(true)
            .build(),
    )
}

fn err(code: StatusCode, msg: String) -> Response {
    (code, msg).into_response()
}

// ---------- upload API ----------
//
// For scripts: the same uploads as the front page, signed in with an upload
// password in the Authorization header (`Bearer <password>`) instead of a
// session, so a request leaves no session behind. Its links are short codes,
// as the front page's, and expire: after a day, or `?expires=` (30m, 12h, 3d;
// at most 30 days), which "my stuff" can change later. The answer is the file's URL as a line of text, or JSON
// when the request accepts it. /docs says all this to a signed-in browser.
//
//     curl -H "Authorization: Bearer $PW" -T photo.jpg https://zigi.zip/api/files/photo.jpg
//     curl -H "Authorization: Bearer $PW" -F file=@photo.jpg https://zigi.zip/api/files

/// The upload password in the request's Authorization header.
fn bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.trim().split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then(|| token.to_string())
}

fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/json"))
}

/// An API answer: `text` as a line of text, or `value` as JSON.
fn api_reply(
    headers: &HeaderMap,
    status: StatusCode,
    text: String,
    value: serde_json::Value,
) -> Response {
    if wants_json(headers) {
        (status, Json(value)).into_response()
    } else {
        (
            status,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            format!("{text}\n"),
        )
            .into_response()
    }
}

fn api_error(headers: &HeaderMap, status: StatusCode, msg: &str) -> Response {
    let mut res = api_reply(
        headers,
        status,
        format!("error: {msg}"),
        json!({ "error": msg }),
    );
    if status == StatusCode::UNAUTHORIZED {
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer realm=\"zigi.zip\""),
        );
    }
    res
}

/// How long an API upload's link lasts, by default and at most.
const API_EXPIRY_DEFAULT: i64 = 86400;
const API_EXPIRY_MAX: i64 = 30 * 86400;

#[derive(Deserialize, Default)]
struct ApiQuery {
    expires: Option<String>,
}

/// `expires` (30m, 12h, 7d, or seconds) as seconds, within the limits.
fn parse_expiry(v: Option<&str>) -> std::result::Result<i64, String> {
    let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(API_EXPIRY_DEFAULT);
    };
    let (digits, unit) = match v.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => (&v[..i], &v[i..]),
        None => (v, "s"),
    };
    let per = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => 0,
    };
    let n: i64 = digits.parse().unwrap_or(0);
    let secs = n.saturating_mul(per);
    if per == 0 || !(60..=API_EXPIRY_MAX).contains(&secs) {
        return Err("expires is from 1m to 30d, as 30m, 12h or 7d".into());
    }
    Ok(secs)
}

/// Who the request's password signs it in as, or the answer to give.
async fn api_auth(
    st: &AppState,
    headers: &HeaderMap,
    query: &ApiQuery,
) -> std::result::Result<Uploader, Box<Response>> {
    let expires_in = parse_expiry(query.expires.as_deref())
        .map_err(|m| Box::new(api_error(headers, StatusCode::BAD_REQUEST, &m)))?;
    let Some(password) = bearer(headers) else {
        return Err(Box::new(api_error(
            headers,
            StatusCode::UNAUTHORIZED,
            "send an upload password: Authorization: Bearer <password>",
        )));
    };
    match passwd::verify_password(&st.pool, &password).await {
        Ok(Some((id, label))) => Ok(Uploader {
            by: Some(id),
            label,
            note_link_id: None,
            via_link: false,
            expires_at: Some(chrono::Utc::now() + chrono::Duration::seconds(expires_in)),
        }),
        Ok(None) => Err(Box::new(api_error(
            headers,
            StatusCode::UNAUTHORIZED,
            "invalid password",
        ))),
        Err(e) => Err(Box::new(api_error(
            headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("auth: {e}"),
        ))),
    }
}

/// Store a spooled file and answer with its URL.
async fn api_store(st: &AppState, headers: &HeaderMap, s: Spooled, who: &Uploader) -> Response {
    let (name, size, hash) = (s.original_name.clone(), s.size, s.content_hash.clone());
    let expires_at = who.expires_at.map(|t| t.to_rfc3339());
    match store_spooled(st, s, who).await {
        Ok(code) => {
            let url = format!("{}/{}", st.cfg.base_url.trim_end_matches('/'), code);
            api_reply(
                headers,
                StatusCode::CREATED,
                url.clone(),
                json!({
                    "url": url, "code": code, "name": name, "size": size,
                    "sha256": hash, "expires_at": expires_at,
                }),
            )
        }
        Err((status, msg)) => api_error(headers, status, &msg),
    }
}

/// POST /api/files: a multipart form with a `file` field.
async fn api_upload(
    State(st): State<AppState>,
    Query(query): Query<ApiQuery>,
    headers: HeaderMap,
    mut mp: Multipart,
) -> Response {
    // Checked before the body is read, so a wrong password costs no upload.
    let who = match api_auth(&st, &headers, &query).await {
        Ok(w) => w,
        Err(res) => return *res,
    };
    let mut spooled: Option<Spooled> = None;
    loop {
        let mut field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                discard(&spooled).await;
                return api_error(
                    &headers,
                    StatusCode::BAD_REQUEST,
                    &format!("multipart: {e}"),
                );
            }
        };
        if field.name() != Some("file") {
            continue;
        }
        match spool(&mut field, spool_path(&st), None).await {
            Ok(s) => {
                if let Some(old) = spooled.replace(s) {
                    let _ = tokio::fs::remove_file(&old.tmp).await;
                }
            }
            Err(SpoolError::Io(m)) => {
                discard(&spooled).await;
                return api_error(&headers, StatusCode::INTERNAL_SERVER_ERROR, &m);
            }
            Err(SpoolError::TooLarge) => unreachable!("no cap"),
        }
    }
    let Some(s) = spooled else {
        return api_error(&headers, StatusCode::BAD_REQUEST, "no file field");
    };
    api_store(&st, &headers, s, &who).await
}

/// PUT /api/files/<name>: the request's body is the file, named <name>.
async fn api_put(
    State(st): State<AppState>,
    AxPath(name): AxPath<String>,
    Query(query): Query<ApiQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let who = match api_auth(&st, &headers, &query).await {
        Ok(w) => w,
        Err(res) => return *res,
    };
    let name = name.trim();
    if name.is_empty() || name.len() > 255 || name.contains(['/', '\\']) {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            "name the file in the URL: /api/files/<name>",
        );
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string());
    let s = match spool_stream(
        body.into_data_stream(),
        spool_path(&st),
        None,
        name.to_string(),
        content_type,
    )
    .await
    {
        Ok(s) => s,
        Err(SpoolError::Io(m)) => {
            return api_error(&headers, StatusCode::INTERNAL_SERVER_ERROR, &m)
        }
        Err(SpoolError::TooLarge) => unreachable!("no cap"),
    };
    api_store(&st, &headers, s, &who).await
}

/// Delete links past their expiry, every few minutes, for as long as the
/// server runs; their files go too, when no other link has them.
async fn purge_expired(st: AppState) {
    let mut every = tokio::time::interval(std::time::Duration::from_secs(300));
    loop {
        every.tick().await;
        chunked::purge_unfinished(&st).await;
        let codes = match links::expired(&st.pool).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(?e, "could not list expired links");
                continue;
            }
        };
        for code in codes {
            match delete_link(&st, &code).await {
                Ok(_) => tracing::info!(%code, "deleted an expired link"),
                Err(e) => tracing::warn!(%code, ?e, "could not delete an expired link"),
            }
        }
    }
}

// ---------- docs ----------

/// The API's documentation, for a signed-in browser.
async fn docs(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let signed_in = match session::current(&st.pool, &headers).await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("auth: {e}")),
    };
    let Some(s) = signed_in else {
        return front_error(StatusCode::UNAUTHORIZED, "sign in to read the API docs");
    };
    Html(templates::render(
        "docs.html",
        context! {
            title => "zigi.zip · API",
            signed_in => s.label,
            base_url => st.cfg.base_url.trim_end_matches('/'),
            default_days => API_EXPIRY_DEFAULT / 86400,
            max_days => API_EXPIRY_MAX / 86400,
        },
    ))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_may_delete_a_note() {
        assert!(may_delete_note(Some(7), Some(7)));
        assert!(!may_delete_note(Some(7), Some(8)), "someone else");
        assert!(!may_delete_note(Some(7), None), "not signed in");
        assert!(!may_delete_note(None, Some(7)), "a note with no owner");
        assert!(!may_delete_note(None, None));
    }

    #[test]
    fn search_param_is_trimmed_and_encoded() {
        assert_eq!(q_param("  "), "");
        assert_eq!(q_param(" a b&c "), "&q=a%20b%26c");
        assert_eq!(q_trimmed(Some(&"x".repeat(500))).len(), 200);
    }

    #[test]
    fn admin_page_and_more_rows_render() {
        let file = context! {
            code => "Abc", original_name => "a<b>.txt", size_bytes => 3,
            uploaded_at => "2026-01-01T00:00:00Z", created_by_label => "bob",
        };
        let page = templates::render(
            "admin_view.html",
            context! {
                title => "t", admin_label => "alice", password => "pw", flash => "",
                files => context! { rows => vec![file.clone()], total => 150, next => 100 },
                files_total => 300, q => "a b",
                pastes => context! { rows => Vec::<minijinja::Value>::new(), total => 0, next => () },
                short_links => context! { rows => Vec::<minijinja::Value>::new(), total => 0, next => () },
                passwords => Vec::<minijinja::Value>::new(), sessions => 0, cache => (),
            },
        );
        assert!(page.contains("files (150 of 300)"));
        assert!(page.contains(r#"data-list="files" data-next="100""#));
        assert!(page.contains(r#"<input type="hidden" name="q" value="a b">"#));
        assert!(page.contains("a&lt;b&gt;.txt"));
        for list in ["files", "notes", "links"] {
            let rows = templates::render(
                "admin_more.html",
                context! { list => list, rows => vec![file.clone()], password => "pw", q => "" },
            );
            assert!(rows.contains(r#"value="Abc""#), "{list}");
        }
    }

    #[test]
    fn my_search_renders() {
        let mine = context! {
            rows => Vec::<minijinja::Value>::new(),
            counts => context! { all => 5, files => 5, notes => 0, links => 0 },
            files_total => "1 KB", q => "zz", q_param => "&q=zz",
            page => 1, pages => 1, first => 0, last => 0, total => 0,
        };
        let page = templates::render("index.html", context! { signed_in => "bob", mine => mine });
        assert!(page.contains(r#"name="q" value="zz""#));
        assert!(page.contains("nothing matches"));
    }

    #[test]
    fn my_mixed_list_renders() {
        let t = when(chrono::Utc::now());
        let rows = vec![
            context! {
                kind => "link", code => "Url", at => t.clone(), name => "https://example.com/",
                size => (), note => (), via_link => false, expires => (), files => 0, updated => (),
            },
            context! {
                kind => "note", code => "Note", at => t.clone(), name => (),
                size => (), note => (), via_link => false, expires => t.clone(), files => 2,
                updated => t.clone(),
            },
            context! {
                kind => "file", code => "File", at => t.clone(), name => "a.txt",
                size => "3 KB", note => "Note", via_link => true, expires => t.clone(), files => 0,
                updated => (),
            },
        ];
        let mine = context! {
            rows => rows,
            counts => context! { all => 60, files => 20, notes => 20, links => 20 },
            files_total => "60 KB", q => "", q_param => "",
            page => 2, pages => 3, first => 26, last => 50, total => 60,
        };
        let page = templates::render("index.html", context! { signed_in => "bob", mine => mine });
        // One table, rows in the order given, each labelled with its kind.
        assert_eq!(page.matches("<tbody>").count(), 1);
        let (l, n, f) = (
            page.find(r#"<span class="tag">short link</span>"#).unwrap(),
            page.find(r#"<span class="tag">note</span>"#).unwrap(),
            page.find(r#"<span class="tag">file</span>"#).unwrap(),
        );
        assert!(l < n && n < f);
        assert!(!page.contains("tab="));
        assert!(page.contains(r#"href="https:&#x2f;&#x2f;example.com&#x2f;""#));
        assert!(page.contains("and the 2 files in it"));
        assert!(page.contains("with <a href=\"/Note\">Note</a>"));
        assert!(page.contains(r#"<a rel="next" href="/my?page=3">"#));
        assert!(page.contains(r#"href="/my?page=1">"#));
        assert!(page.contains("26–50 of 60"));
    }

    #[test]
    fn expiry() {
        assert_eq!(parse_expiry(None), Ok(API_EXPIRY_DEFAULT));
        assert_eq!(parse_expiry(Some("")), Ok(API_EXPIRY_DEFAULT));
        assert_eq!(parse_expiry(Some("30m")), Ok(1800));
        assert_eq!(parse_expiry(Some("12h")), Ok(43200));
        assert_eq!(parse_expiry(Some("30d")), Ok(API_EXPIRY_MAX));
        assert_eq!(parse_expiry(Some("3600")), Ok(3600));
        for bad in [
            "31d",
            "59s",
            "0m",
            "2w",
            "h",
            "-1d",
            "1.5h",
            "99999999999999999999d",
        ] {
            assert!(parse_expiry(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn upload_result_offers_expiry() {
        let page = templates::render(
            "index.html",
            context! {
                title => "t", signed_in => "tester", result_kind => "uploaded",
                result_url => "https://zigi.zip/Abc", result_code => "Abc",
                result_expires => when(chrono::Utc::now()),
            },
        );
        assert!(page.contains(r#"<input type="hidden" name="code" value="Abc">"#));
        assert!(page.contains("expires <time"));
        let never = templates::render(
            "index.html",
            context! { title => "t", result_kind => "uploaded", result_url => "u", result_code => "Abc" },
        );
        assert!(never.contains("expires never"));
        // Every expiry choice starts at a day.
        assert!(!never.contains(r#"<option value="never" selected>"#));
        assert!(never.contains(r#"<option value="1d" selected>"#));
    }

    #[test]
    fn bearer_token() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer(&h), None);
        h.insert(header::AUTHORIZATION, "Bearer two words".parse().unwrap());
        assert_eq!(bearer(&h).as_deref(), Some("two words"));
        h.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(bearer(&h), None);
    }
}

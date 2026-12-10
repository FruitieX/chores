mod bedtime;
mod domain;
mod error;
mod oidc;
#[cfg(test)]
mod tests;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use domain::{Household, Operation, Settings};
use error::{ApiError, Result};
use rand::{TryRng, rngs::SysRng};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use tower_http::services::{ServeDir, ServeFile};

#[derive(Clone)]
struct Server {
    db: Arc<Mutex<Connection>>,
    origin: Arc<String>,
    limits: Arc<Mutex<HashMap<String, (u32, i64)>>>,
    csp: Arc<String>,
    oidc: Option<Arc<oidc::Oidc>>,
}

/// Sessions from a password sign-in last 90 days.
const PASSWORD_SESSION_SECONDS: i64 = 90 * 86400;
/// Sessions from a provider sign-in last 365 days and renew themselves while in use.
const SLIDING_SESSION_SECONDS: i64 = 365 * 86400;

/// Hash of the inline WebGL patch the homelab gateway injects together with the
/// feedback widget (`EARLY_PATCH` in homelab's `apps/feedback-hub/widget-injection.lua`).
const FEEDBACK_EARLY_PATCH_HASH: &str = "'sha256-7Arh+CajVFiRR3s4fb+pZF1SzlEm2jLxki4eJ/fC7Ig='";

/// The page's CSP; `feedback_hub` is the origin of an injected feedback widget, if any.
fn content_security_policy(feedback_hub: Option<&str>) -> String {
    let (script, connect) = match feedback_hub {
        Some(hub) => (
            format!("'self' {hub} {FEEDBACK_EARLY_PATCH_HASH}"),
            format!("'self' {hub}"),
        ),
        None => ("'self'".into(), "'self'".into()),
    };
    format!(
        "default-src 'self'; script-src {script}; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src {connect}; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'; form-action 'self'"
    )
}
impl Server {
    fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.db.lock().map_err(ApiError::internal)
    }
    fn limit(&self, key: &str, max: u32) -> Result<()> {
        let now = Utc::now().timestamp();
        let mut map = self.limits.lock().map_err(ApiError::internal)?;
        map.retain(|_, v| v.1 > now);
        let item = map.entry(key.into()).or_insert((0, now + 300));
        item.0 += 1;
        if item.0 > max {
            Err(ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Try again in five minutes.".into(),
            ))
        } else {
            Ok(())
        }
    }
}
fn token() -> String {
    let mut bytes = [0u8; 32];
    SysRng
        .try_fill_bytes(&mut bytes)
        .expect("operating system random number generator failed");
    hex(&bytes)
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn digest(value: &str) -> String {
    hex(&Sha256::digest(value.as_bytes()))
}
fn email(value: &str) -> Result<String> {
    let v = value.trim().to_lowercase();
    if v.len() > 254 || !v.contains('@') || v.chars().any(char::is_whitespace) {
        Err(ApiError::bad("Enter a valid email address."))
    } else {
        Ok(v)
    }
}
fn password(value: &str) -> Result<()> {
    if value.chars().count() < 12 || value.len() > 256 {
        Err(ApiError::bad(
            "Passwords need at least 12 characters (up to 256 bytes).",
        ))
    } else {
        Ok(())
    }
}
static AUTH_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
async fn hash(value: String) -> Result<String> {
    password(&value)?;
    let _permit = AUTH_SLOTS.acquire().await.map_err(ApiError::internal)?;
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(value.as_bytes())
            .map(|h| h.to_string())
            .map_err(ApiError::internal)
    })
    .await
    .map_err(ApiError::internal)?
}
async fn verify(value: String, hashed: String) -> Result<bool> {
    if value.len() > 256 {
        return Ok(false);
    }
    let _permit = AUTH_SLOTS.acquire().await.map_err(ApiError::internal)?;
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hashed).is_ok_and(|h| {
            Argon2::default()
                .verify_password(value.as_bytes(), &h)
                .is_ok()
        })
    })
    .await
    .map_err(ApiError::internal)
}
fn initialize(path: &std::path::Path) -> Result<Connection> {
    let mut db = Connection::open(path)?;
    db.busy_timeout(std::time::Duration::from_secs(10))?;
    let mode = std::env::var("CHORES_SQLITE_JOURNAL_MODE").unwrap_or("WAL".into());
    if !["WAL", "DELETE"].contains(&mode.as_str()) {
        return Err(ApiError::bad("Unsupported journal mode."));
    }
    db.pragma_update(None, "journal_mode", mode)?;
    db.pragma_update(None, "synchronous", "EXTRA")?;
    db.pragma_update(None, "foreign_keys", true)?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > 3 {
        return Err(ApiError::bad("This database needs a newer Chores release."));
    }
    db.execute_batch("BEGIN IMMEDIATE;
      CREATE TABLE IF NOT EXISTS household(id INTEGER PRIMARY KEY CHECK(id=1), state TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS users(id TEXT PRIMARY KEY CHECK(id IN ('a','b')), email TEXT UNIQUE NOT NULL, password TEXT NOT NULL, recovery TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS sessions(hash TEXT PRIMARY KEY, person TEXT NOT NULL REFERENCES users(id), expires INTEGER NOT NULL);
      CREATE TABLE IF NOT EXISTS operations(id TEXT PRIMARY KEY,person TEXT NOT NULL,payload TEXT NOT NULL);
      COMMIT;")?;
    if version < 2 {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row("SELECT state FROM household WHERE id=1", [], |r| r.get(0))
            .optional()?;
        if let Some(raw) = raw {
            let mut h = domain::migrate_legacy(serde_json::from_str(&raw)?)?;
            h.revision += 1;
            write(&tx, &h)?;
        }
        tx.pragma_update(None, "user_version", 2)?;
        tx.commit()?;
    }
    if version < 3 {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let has_sliding: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='sliding')",
            [],
            |r| r.get(0),
        )?;
        if !has_sliding {
            tx.execute_batch(
                "ALTER TABLE sessions ADD COLUMN sliding INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        tx.execute_batch("CREATE TABLE IF NOT EXISTS oidc_identities(issuer TEXT NOT NULL, sub TEXT NOT NULL, person TEXT NOT NULL UNIQUE REFERENCES users(id), PRIMARY KEY(issuer, sub));")?;
        tx.pragma_update(None, "user_version", 3)?;
        tx.commit()?;
    }
    Ok(db)
}
fn read(db: &Connection) -> Result<Household> {
    let raw: String = db.query_row("SELECT state FROM household WHERE id=1", [], |r| r.get(0))?;
    Ok(serde_json::from_str(&raw)?)
}
fn write(db: &Connection, h: &Household) -> Result<()> {
    db.execute(
        "UPDATE household SET state=?1 WHERE id=1",
        [serde_json::to_string(h)?],
    )?;
    Ok(())
}
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.split(';')
                .map(str::trim)
                .find_map(|c| c.strip_prefix(name)?.strip_prefix('='))
        })
}
fn secure(server: &Server) -> &'static str {
    if server.origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    }
}
fn session_cookie(server: &Server, raw: &str, max_age: i64) -> Result<HeaderValue> {
    format!(
        "chores_session={raw}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
        secure(server)
    )
    .parse()
    .map_err(ApiError::internal)
}
/// The signed-in person, and a renewed cookie when a sliding session was extended.
fn session(server: &Server, headers: &HeaderMap) -> Result<(String, Option<HeaderValue>)> {
    let raw = cookie(headers, "chores_session")
        .filter(|s| s.len() == 64)
        .ok_or_else(ApiError::unauthorized)?;
    let now = Utc::now().timestamp();
    let db = server.conn()?;
    let (person, expires, sliding): (String, i64, bool) = db
        .query_row(
            "SELECT person,expires,sliding FROM sessions WHERE hash=?1 AND expires>?2",
            params![digest(raw), now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(ApiError::unauthorized)?;
    // Renew at most daily, so ordinary polling does not write on every request.
    if sliding && expires < now + SLIDING_SESSION_SECONDS - 86400 {
        db.execute(
            "UPDATE sessions SET expires=?1 WHERE hash=?2",
            params![now + SLIDING_SESSION_SECONDS, digest(raw)],
        )?;
        return Ok((
            person,
            Some(session_cookie(server, raw, SLIDING_SESSION_SECONDS)?),
        ));
    }
    Ok((person, None))
}
fn actor(server: &Server, headers: &HeaderMap) -> Result<String> {
    session(server, headers).map(|(person, _)| person)
}
/// Stores a new session for `person` and returns the cookie that carries it.
fn create_session(
    server: &Server,
    db: &Connection,
    person: &str,
    sliding: bool,
) -> Result<HeaderMap> {
    let raw = token();
    let now = Utc::now().timestamp();
    let lifetime = if sliding {
        SLIDING_SESSION_SECONDS
    } else {
        PASSWORD_SESSION_SECONDS
    };
    db.execute("DELETE FROM sessions WHERE expires<=?1", [now])?;
    db.execute(
        "INSERT INTO sessions(hash,person,expires,sliding) VALUES(?1,?2,?3,?4)",
        params![digest(&raw), person, now + lifetime, sliding],
    )?;
    let mut headers = HeaderMap::new();
    headers.insert(header::SET_COOKIE, session_cookie(server, &raw, lifetime)?);
    Ok(headers)
}
fn sign_in(
    server: &Server,
    person: &str,
    recovery: Value,
    expected_password: &str,
) -> Result<(HeaderMap, Json<Value>)> {
    let db = server.conn()?;
    let current: String =
        db.query_row("SELECT password FROM users WHERE id=?1", [person], |r| {
            r.get(0)
        })?;
    if current != expected_password {
        return Err(ApiError::unauthorized());
    }
    let headers = create_session(server, &db, person, false)?;
    Ok((
        headers,
        Json(json!({"person":person,"recoveryCodes":recovery})),
    ))
}
async fn guard(State(server): State<Server>, request: Request, next: Next) -> Response {
    if !["GET", "HEAD", "OPTIONS"].contains(&request.method().as_str())
        && request
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            != Some(server.origin.as_str())
    {
        return ApiError(
            StatusCode::FORBIDDEN,
            "Open Chores at its configured address before making changes.".into(),
        )
        .into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "same-origin".parse().unwrap());
    headers.insert("x-frame-options", "DENY".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    if let Ok(csp) = HeaderValue::from_str(&server.csp) {
        headers.insert("content-security-policy", csp);
    }
    response
}
async fn status(
    State(server): State<Server>,
    headers: HeaderMap,
) -> Result<(HeaderMap, Json<Value>)> {
    let setup = server
        .conn()?
        .query_row("SELECT EXISTS(SELECT 1 FROM users)", [], |r| {
            r.get::<_, bool>(0)
        })?;
    let (person, renewed) = match session(&server, &headers) {
        Ok((person, renewed)) => (Some(person), renewed),
        Err(_) => (None, None),
    };
    let mut response = HeaderMap::new();
    if let Some(cookie) = renewed {
        response.insert(header::SET_COOKIE, cookie);
    }
    Ok((
        response,
        Json(json!({"initialized":setup,"person":person,"oidc":server.oidc.is_some()})),
    ))
}
fn redirect(location: &str, cookies: Vec<HeaderValue>) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    let headers = response.headers_mut();
    if let Ok(location) = HeaderValue::from_str(location) {
        headers.insert(header::LOCATION, location);
    }
    for cookie in cookies {
        headers.append(header::SET_COOKIE, cookie);
    }
    response
}
fn clear_state_cookie(server: &Server) -> Vec<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{}=; Path=/auth; HttpOnly; SameSite=Lax; Max-Age=0{}",
        oidc::STATE_COOKIE,
        secure(server)
    ))
    .into_iter()
    .collect()
}
fn signin_refused(server: &Server, code: &str, detail: impl std::fmt::Display) -> Response {
    tracing::warn!("provider sign-in refused ({code}): {detail}");
    redirect(&format!("/?signin={code}"), clear_state_cookie(server))
}
async fn oidc_login(State(server): State<Server>) -> Response {
    let Some(provider) = server.oidc.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::task::spawn_blocking(move || provider.start()).await {
        Ok(Ok((url, state))) => {
            let cookie = HeaderValue::from_str(&format!(
                "{}={state}; Path=/auth; HttpOnly; SameSite=Lax; Max-Age={}{}",
                oidc::STATE_COOKIE,
                oidc::STATE_SECONDS,
                secure(&server)
            ));
            redirect(&url, cookie.into_iter().collect())
        }
        Ok(Err(e)) => signin_refused(&server, e.code(), e),
        Err(e) => signin_refused(&server, "failed", e),
    }
}
#[derive(Deserialize)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}
/// Finds the local account for a provider identity, linking it on first sign-in
/// through `CHORES_OIDC_USER_MAP`. Returns a refusal code on failure.
fn link_identity(
    db: &mut Connection,
    config: &oidc::OidcConfig,
    identity: &oidc::Identity,
) -> std::result::Result<String, (&'static str, String)> {
    let internal = |e: rusqlite::Error| ("failed", e.to_string());
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(internal)?;
    if let Some(person) = tx
        .query_row(
            "SELECT person FROM oidc_identities WHERE issuer=?1 AND sub=?2",
            params![identity.issuer, identity.sub],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(internal)?
    {
        return Ok(person);
    }
    let username = identity.username.as_deref().unwrap_or("").to_lowercase();
    let Some(account) = config.user_map.get(&username) else {
        return Err((
            "not-linked",
            format!("{username:?} ({}) has no Chores account", identity.sub),
        ));
    };
    let person = tx
        .query_row(
            "SELECT id FROM users WHERE id=?1 OR email=?1",
            [account],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(internal)?
        .ok_or_else(|| {
            (
                "not-linked",
                format!("CHORES_OIDC_USER_MAP names unknown account {account:?}"),
            )
        })?;
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM oidc_identities WHERE person=?1)",
            [&person],
            |r| r.get::<_, bool>(0),
        )
        .map_err(internal)?
    {
        return Err((
            "not-linked",
            format!("account {person} is already linked to another identity"),
        ));
    }
    tx.execute(
        "INSERT INTO oidc_identities(issuer,sub,person) VALUES(?1,?2,?3)",
        params![identity.issuer, identity.sub, person],
    )
    .map_err(internal)?;
    tx.commit().map_err(internal)?;
    tracing::info!("linked {username} ({}) to account {person}", identity.sub);
    Ok(person)
}
async fn oidc_callback(
    State(server): State<Server>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Response {
    let Some(provider) = server.oidc.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(error) = query.error {
        return signin_refused(&server, "failed", format!("provider returned {error}"));
    }
    let (Some(state), Some(code)) = (query.state, query.code) else {
        return signin_refused(&server, "failed", "callback without state or code");
    };
    let login = match provider.take_login(&state, cookie(&headers, oidc::STATE_COOKIE)) {
        Ok(login) => login,
        Err(e) => return signin_refused(&server, e.code(), e),
    };
    let identity = match tokio::task::spawn_blocking({
        let provider = provider.clone();
        move || provider.finish(&login, &code)
    })
    .await
    {
        Ok(Ok(identity)) => identity,
        Ok(Err(e)) => return signin_refused(&server, e.code(), e),
        Err(e) => return signin_refused(&server, "failed", e),
    };
    let signed_in = (|| -> std::result::Result<HeaderMap, (&'static str, String)> {
        let mut db = server.conn().map_err(|e| ("failed", e.1))?;
        let person = link_identity(&mut db, &provider.config, &identity)?;
        create_session(&server, &db, &person, true).map_err(|e| ("failed", e.1))
    })();
    match signed_in {
        Ok(session) => {
            let mut cookies = clear_state_cookie(&server);
            cookies.extend(session.get_all(header::SET_COOKIE).iter().cloned());
            redirect("/", cookies)
        }
        Err((code, detail)) => signin_refused(&server, code, detail),
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Setup {
    settings: Settings,
    emails: [String; 2],
    passwords: [String; 2],
}
async fn setup(
    State(server): State<Server>,
    Json(input): Json<Setup>,
) -> Result<(HeaderMap, Json<Value>)> {
    server.limit("setup", 10)?;
    if server
        .conn()?
        .query_row("SELECT EXISTS(SELECT 1 FROM users)", [], |r| {
            r.get::<_, bool>(0)
        })?
    {
        return Err(ApiError::bad(
            "This household has already been set up. Sign in.",
        ));
    }
    domain::valid_settings(&input.settings)?;
    let emails = [email(&input.emails[0])?, email(&input.emails[1])?];
    if emails[0] == emails[1] {
        return Err(ApiError::bad(
            "Use a separate email address for each account.",
        ));
    }
    let hashes = [
        hash(input.passwords[0].clone()).await?,
        hash(input.passwords[1].clone()).await?,
    ];
    let recoveries = [token(), token()];
    let h = Household::new(input.settings);
    {
        let mut db = server.conn()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if tx.query_row("SELECT EXISTS(SELECT 1 FROM users)", [], |r| {
            r.get::<_, bool>(0)
        })? {
            return Err(ApiError::conflict());
        }
        for (i, id) in ["a", "b"].iter().enumerate() {
            tx.execute(
                "INSERT INTO users VALUES(?1,?2,?3,?4)",
                params![id, emails[i], hashes[i], digest(&recoveries[i])],
            )?;
        }
        tx.execute(
            "INSERT INTO household VALUES(1,?1)",
            [serde_json::to_string(&h)?],
        )?;
        tx.commit()?;
    }
    sign_in(&server, "a", json!(recoveries), &hashes[0])
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Login {
    email: String,
    password: String,
}
async fn login(
    State(server): State<Server>,
    Json(input): Json<Login>,
) -> Result<(HeaderMap, Json<Value>)> {
    server.limit("login-global", 100)?;
    let email = email(&input.email)?;
    server.limit(&format!("login:{email}"), 15)?;
    let user = server
        .conn()?
        .query_row(
            "SELECT id,password FROM users WHERE email=?1",
            [email],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    // Always perform an Argon2 verification so nonexistent accounts do not have a cheap timing path.
    let (id,hashed)=user.unwrap_or_else(||("".into(),"$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0c2FsdA$11QdSE2dBvxz6PbjWGqmVsJN+QMaoETdqha3HV4ht7U".into()));
    if !verify(input.password, hashed.clone()).await? || id.is_empty() {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "Email or password did not match.".into(),
        ));
    }
    sign_in(&server, &id, Value::Null, &hashed)
}
async fn logout(
    State(server): State<Server>,
    headers: HeaderMap,
) -> Result<(HeaderMap, Json<Value>)> {
    actor(&server, &headers)?;
    if let Some(raw) = cookie(&headers, "chores_session") {
        server
            .conn()?
            .execute("DELETE FROM sessions WHERE hash=?1", [digest(raw)])?;
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        "chores_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
            .parse()
            .unwrap(),
    );
    Ok((headers, Json(json!({"ok":true}))))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Recover {
    email: String,
    code: String,
    password: String,
}
async fn recover(
    State(server): State<Server>,
    Json(input): Json<Recover>,
) -> Result<(HeaderMap, Json<Value>)> {
    server.limit("recovery", 15)?;
    let email = email(&input.email)?;
    let id = server
        .conn()?
        .query_row(
            "SELECT id FROM users WHERE email=?1 AND recovery=?2",
            params![email, digest(input.code.trim())],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| ApiError::bad("Email or recovery code did not match."))?;
    let hashed = hash(input.password).await?;
    let code = token();
    {
        let mut db = server.conn()?;
        let tx = db.transaction()?;
        let changed = tx.execute(
            "UPDATE users SET password=?1,recovery=?2 WHERE id=?3 AND recovery=?4",
            params![hashed, digest(&code), id, digest(input.code.trim())],
        )?;
        if changed != 1 {
            return Err(ApiError::conflict());
        }
        tx.execute("DELETE FROM sessions WHERE person=?1", [&id])?;
        tx.commit()?;
    }
    sign_in(&server, &id, json!({"person":id,"code":code}), &hashed)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PasswordChange {
    current: String,
    password: String,
}
async fn change_password(
    State(server): State<Server>,
    headers: HeaderMap,
    Json(input): Json<PasswordChange>,
) -> Result<(HeaderMap, Json<Value>)> {
    let id = actor(&server, &headers)?;
    server.limit(&format!("password:{id}"), 10)?;
    let previous: String =
        server
            .conn()?
            .query_row("SELECT password FROM users WHERE id=?1", [&id], |r| {
                r.get(0)
            })?;
    if !verify(input.current, previous.clone()).await? {
        return Err(ApiError::bad("Current password did not match."));
    }
    let hashed = hash(input.password).await?;
    let code = token();
    {
        let mut db = server.conn()?;
        let tx = db.transaction()?;
        if tx.execute(
            "UPDATE users SET password=?1,recovery=?2 WHERE id=?3 AND password=?4",
            params![hashed, digest(&code), id, previous],
        )? != 1
        {
            return Err(ApiError::conflict());
        }
        tx.execute("DELETE FROM sessions WHERE person=?1", [&id])?;
        tx.commit()?;
    }
    sign_in(&server, &id, json!({"person":id,"code":code}), &hashed)
}
fn snapshot(server: &Server, person: String) -> Result<Value> {
    let db = server.conn()?;
    let h = read(&db)?;
    let today = Utc::now()
        .with_timezone(&chrono_tz::Europe::Helsinki)
        .date_naive();
    let schedule = h.schedule()?;
    let mut household = serde_json::to_value(h)?;
    household["overrides"] = json!(schedule.overrides);
    household["swaps"] = json!(schedule.swaps);
    household["bedtimeStarts"] = json!(schedule.starts);
    Ok(json!({"person":person,"household":household,"today":today.to_string()}))
}
async fn state(State(server): State<Server>, headers: HeaderMap) -> Result<Json<Value>> {
    let person = actor(&server, &headers)?;
    Ok(Json(snapshot(&server, person)?))
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Mutation {
    id: String,
    revision: u64,
    operation: Operation,
}
fn mutate_db(
    db: &mut Connection,
    person: &str,
    input: Mutation,
    today: chrono::NaiveDate,
) -> Result<()> {
    if input.id.len() > 80 || input.id.len() < 16 {
        return Err(ApiError::bad("Invalid request identifier."));
    }
    let payload = serde_json::to_string(&input.operation)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some((old_person, old_payload)) = tx
        .query_row(
            "SELECT person,payload FROM operations WHERE id=?1",
            [&input.id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    {
        if old_person != person || old_payload != payload {
            return Err(ApiError::conflict());
        }
        return Ok(());
    }
    let mut h = read(&tx)?;
    if h.revision != input.revision
        && !matches!(
            &input.operation,
            Operation::Complete { .. } | Operation::Undo { .. }
        )
    {
        return Err(ApiError::conflict());
    }
    h.apply(input.operation, person, today, &Utc::now().to_rfc3339())?;
    write(&tx, &h)?;
    tx.execute(
        "INSERT INTO operations VALUES(?1,?2,?3)",
        params![input.id, person, payload],
    )?;
    tx.commit()?;
    Ok(())
}
async fn mutate(
    State(server): State<Server>,
    headers: HeaderMap,
    Json(input): Json<Mutation>,
) -> Result<Json<Value>> {
    let person = actor(&server, &headers)?;
    server.limit(&format!("mutation:{person}"), 120)?;
    mutate_db(
        &mut *server.conn()?,
        &person,
        input,
        Utc::now()
            .with_timezone(&chrono_tz::Europe::Helsinki)
            .date_naive(),
    )?;
    Ok(Json(snapshot(&server, person)?))
}
async fn backup(
    State(server): State<Server>,
    headers: HeaderMap,
) -> Result<(HeaderMap, Json<Value>)> {
    actor(&server, &headers)?;
    let h = read(&*server.conn()?)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_DISPOSITION,
        "attachment; filename=chores-backup.json".parse().unwrap(),
    );
    Ok((headers, Json(json!({"version":2,"household":h}))))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Restore {
    revision: u64,
    version: u32,
    household: Value,
}
async fn restore(
    State(server): State<Server>,
    headers: HeaderMap,
    Json(input): Json<Restore>,
) -> Result<Json<Value>> {
    let person = actor(&server, &headers)?;
    if person != "a" {
        return Err(ApiError::forbidden());
    }
    let mut household = match input.version {
        1 => domain::migrate_legacy(input.household)?,
        2 => serde_json::from_value::<Household>(input.household)?,
        _ => return Err(ApiError::bad("Unsupported backup version.")),
    };
    household.validate()?;
    {
        let mut db = server.conn()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = read(&tx)?;
        if existing.revision != input.revision {
            return Err(ApiError::conflict());
        }
        household.revision = existing.revision + 1;
        write(&tx, &household)?;
        tx.commit()?;
    }
    Ok(Json(snapshot(&server, person)?))
}
async fn ready(State(server): State<Server>) -> Result<Json<Value>> {
    server
        .conn()?
        .query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?;
    Ok(Json(json!({"status":"ok"})))
}
fn app(server: Server, static_dir: PathBuf) -> Router {
    Router::new()
        .route(
            "/api/health",
            get(|| async { Json(json!({"status":"ok"})) }),
        )
        .route("/api/ready", get(ready))
        .route("/api/auth/status", get(status))
        .route("/api/auth/setup", post(setup))
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/recover", post(recover))
        .route("/api/auth/password", post(change_password))
        .route("/api/state", get(state))
        .route("/auth/login", get(oidc_login))
        .route("/auth/callback", get(oidc_callback))
        .route("/api/operations", post(mutate))
        .route("/api/backup", get(backup))
        .route("/api/restore", post(restore))
        .fallback_service(
            ServeDir::new(&static_dir)
                .not_found_service(ServeFile::new(static_dir.join("index.html"))),
        )
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(server.clone(), guard))
        .with_state(server)
}
#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    let data = PathBuf::from(std::env::var("CHORES_DATA_DIR").unwrap_or("data".into()));
    std::fs::create_dir_all(&data)?;
    let db = initialize(&data.join("chores.sqlite3")).map_err(|e| e.1)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            data.join("chores.sqlite3"),
            std::fs::Permissions::from_mode(0o600),
        )?;
    }
    if std::env::args().nth(1).as_deref() == Some("--backup") {
        let path = std::env::args()
            .nth(2)
            .ok_or("Supply a destination for --backup")?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        db.backup("main", path, None::<fn(rusqlite::backup::Progress)>)?;
        return Ok(());
    }
    let origin = std::env::var("CHORES_ORIGIN").unwrap_or("http://localhost:3101".into());
    let origin = origin.trim_end_matches('/').to_string();
    if !(origin.starts_with("http://") || origin.starts_with("https://")) {
        return Err("CHORES_ORIGIN must be an HTTP(S) origin".into());
    }
    let feedback_hub = std::env::var("CHORES_FEEDBACK_HUB")
        .ok()
        .map(|hub| hub.trim_end_matches('/').to_string())
        .filter(|hub| !hub.is_empty());
    if let Some(hub) = &feedback_hub
        && (!(hub.starts_with("http://") || hub.starts_with("https://"))
            || hub.contains([' ', ';', '\'', '"']))
    {
        return Err("CHORES_FEEDBACK_HUB must be an HTTP(S) origin".into());
    }
    let oidc = oidc::OidcConfig::from_env(&origin)?.map(|config| {
        tracing::info!("provider sign-in enabled through {}", config.issuer);
        Arc::new(oidc::Oidc::new(config))
    });
    let server = Server {
        db: Arc::new(Mutex::new(db)),
        origin: Arc::new(origin),
        limits: Arc::new(Mutex::new(HashMap::new())),
        csp: Arc::new(content_security_policy(feedback_hub.as_deref())),
        oidc,
    };
    let bind = std::env::var("CHORES_BIND").unwrap_or("127.0.0.1:3002".into());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!("Chores listening on {bind}");
    axum::serve(
        listener,
        app(
            server,
            PathBuf::from(std::env::var("CHORES_STATIC_DIR").unwrap_or("dist".into())),
        ),
    )
    .with_graceful_shutdown(async {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    })
    .await?;
    Ok(())
}

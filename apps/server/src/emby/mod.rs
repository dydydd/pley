//! The Emby-compatible API (docs/COMPATIBILITY.md): Emby's apps (Emby for
//! Android, Android TV, iOS and Kodi, Emby Theater) and others built on its
//! API, such as Infuse, sign in to Pley and browse, play and keep their
//! watch state in it, as each user may. It is on Pley's own port by
//! default; Settings → Network turns it off or gives it a port of its own.
//!
//! Its clients sign in with a password (`/Users/AuthenticateByName`) for a
//! token for other apps ([`crate::auth::compatibility`]): such tokens work
//! on this API only, and Pley's own tokens never on it. Paths are
//! case-insensitive, as Emby's are, and ids are [`ids`].

pub mod ids;

mod dto;
mod editing;
mod items;
mod lists;
mod playback;
mod profile;
mod socket;
mod subtitles;
mod system;
mod users;

pub(crate) use socket::Remotes;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
use tower::util::MapRequest;

use crate::auth::{AuthUser, UsedFrom, compatibility};
use crate::error::AppError;
use crate::state::AppState;

/// The Emby version reported to clients. Emby's apps read three or four
/// numbers, and take no server older than 4.0.
pub const VERSION: &str = "4.10.2.0";

/// The product clients are told, by which they tell Emby from other servers.
pub const PRODUCT: &str = "Emby Server";

// ------------------------------------------------------------------ errors

#[derive(Debug)]
pub enum EmbyError {
    Unauthorized,
    Forbidden,
    /// A `userId` that is another account's (`403`).
    NotTheCaller,
    NotFound,
    BadRequest(String),
    Unavailable(String),
    Internal(anyhow::Error),
}

pub type EmbyResult<T> = Result<T, EmbyError>;

impl From<AppError> for EmbyError {
    fn from(err: AppError) -> Self {
        match err {
            AppError::Unauthorized
            | AppError::TwoStep(_)
            | AppError::TwoStepSetup(..)
            | AppError::InvalidToken
            | AppError::TokenPlacement
            | AppError::CompatibilityToken => EmbyError::Unauthorized,
            AppError::Forbidden(_) | AppError::ForbiddenAs(..) | AppError::InsufficientScope(_) => EmbyError::Forbidden,
            AppError::NotFound(_) | AppError::SessionStopped(_) => EmbyError::NotFound,
            AppError::BadRequest(m)
            | AppError::Conflict(m)
            | AppError::ConflictWith(m, _)
            | AppError::ConflictAs(_, m) => EmbyError::BadRequest(m),
            AppError::Unavailable(m)
            | AppError::StreamsFull(_, m)
            | AppError::TooManyRequests(m)
            | AppError::NotImplemented(m) => EmbyError::Unavailable(m),
            AppError::Internal(e) => EmbyError::Internal(e),
        }
    }
}

impl From<crate::listing::FilterError> for EmbyError {
    fn from(err: crate::listing::FilterError) -> Self {
        EmbyError::BadRequest(err.0)
    }
}

impl From<sqlx::Error> for EmbyError {
    fn from(err: sqlx::Error) -> Self {
        AppError::from(err).into()
    }
}

impl From<anyhow::Error> for EmbyError {
    fn from(err: anyhow::Error) -> Self {
        EmbyError::Internal(err)
    }
}

impl IntoResponse for EmbyError {
    fn into_response(self) -> Response {
        let (status, detail) = match self {
            EmbyError::Unauthorized => (StatusCode::UNAUTHORIZED, String::new()),
            EmbyError::Forbidden => (StatusCode::FORBIDDEN, String::new()),
            EmbyError::NotTheCaller => {
                (StatusCode::FORBIDDEN, "userId is not this token's account; use a token made on that account".into())
            }
            EmbyError::NotFound => (StatusCode::NOT_FOUND, String::new()),
            EmbyError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            EmbyError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
            EmbyError::Internal(err) => {
                tracing::error!(error = ?err, "internal error in the Emby API");
                (StatusCode::INTERNAL_SERVER_ERROR, String::new())
            }
        };
        (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], detail).into_response()
    }
}

// ------------------------------------------------------------------ clients

/// What a client says of itself in `Authorization: MediaBrowser Client="…",
/// Device="…", DeviceId="…", Version="…", Token="…"` (also written
/// `Emby`, and sent as `X-Emby-Authorization`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Client {
    pub client: Option<String>,
    pub device: Option<String>,
    pub device_id: Option<String>,
    pub version: Option<String>,
    pub token: Option<String>,
}

/// The longest value taken from the header: clients send short names.
const MAX_HEADER_VALUE: usize = 256;

impl Client {
    /// Reads the header's value; `None` when it isn't one of these.
    pub fn parse(value: &str) -> Option<Client> {
        let (scheme, rest) = value.trim().split_once(char::is_whitespace)?;
        if !scheme.eq_ignore_ascii_case("MediaBrowser") && !scheme.eq_ignore_ascii_case("Emby") {
            return None;
        }
        let mut client = Client::default();
        for part in split_params(rest) {
            let Some((key, value)) = part.split_once('=') else { continue };
            let value = value.trim().trim_matches('"');
            // Clients percent-encode values (names with commas and quotes),
            // some with `+` for spaces, as Emby decodes them.
            let value = crate::util::percent_decode(value, true).trim().to_owned();
            if value.is_empty() || value.chars().count() > MAX_HEADER_VALUE || value.chars().any(char::is_control) {
                continue;
            }
            let slot = match key.trim().to_ascii_lowercase().as_str() {
                "client" => &mut client.client,
                "device" => &mut client.device,
                "deviceid" => &mut client.device_id,
                "version" => &mut client.version,
                "token" => &mut client.token,
                _ => continue,
            };
            *slot = Some(value);
        }
        Some(client)
    }

    /// From a request's headers: the authorization header, then the token
    /// headers clients send it in.
    pub fn of(headers: &HeaderMap) -> Client {
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let mut client = [header("authorization"), header("x-emby-authorization")]
            .into_iter()
            .flatten()
            .find_map(Client::parse)
            .unwrap_or_default();
        if client.token.is_none() {
            client.token = [header("x-emby-token"), header("x-mediabrowser-token"), header("x-api-key")]
                .into_iter()
                .flatten()
                .map(str::trim)
                .find(|t| !t.is_empty())
                .map(str::to_owned);
        }
        client
    }

    /// The name of the token a sign-in of this client gets, which the
    /// account page lists: "Emby on Pixel 8".
    pub fn token_name(&self) -> String {
        let client = self.client.as_deref().unwrap_or("Emby app");
        let name = match &self.device {
            Some(device) => format!("{client} on {device}"),
            None => client.to_owned(),
        };
        name.chars().take(compatibility::MAX_NAME_CHARS).collect()
    }

    /// Its device as Now playing shows it: the device's name, or else the
    /// app's.
    pub fn shown_device(&self) -> Option<String> {
        self.device.as_deref().or(self.client.as_deref()).and_then(crate::oauth::clients::clean_name)
    }
}

/// `a="1", b="x, y"`: the parameters, commas inside quotes kept.
fn split_params(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// The token of a request, wherever its client put it: the headers above,
/// or `api_key` / `ApiKey` in the query, which players fetching streams and
/// pictures use.
fn request_token(parts: &Parts, client: &Client) -> Option<String> {
    client.token.clone().or_else(|| query_value(parts.uri.query(), &["api_key", "apikey"]))
}

/// The user of a request from `from` that may come without a token (a
/// stream, a picture): `None` without one, an error for one that doesn't
/// work.
async fn token_user(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    from: Option<std::net::IpAddr>,
) -> EmbyResult<Option<AuthUser>> {
    let token = Client::of(headers).token.or_else(|| query_value(query, &["api_key", "apikey"]));
    match token {
        None => Ok(None),
        Some(token) if token.starts_with(compatibility::PREFIX) => {
            let used = UsedFrom { ip: from.map(|ip| ip.to_string()), user_agent: None };
            let user = state.auth.validate_compatibility(&token, Some(&used)).await.ok_or(EmbyError::Unauthorized)?;
            Ok(Some(this_apis(user)))
        }
        Some(_) => Err(EmbyError::Unauthorized),
    }
}

/// A token's user as this API takes it: never as an administrator, whatever
/// its scopes allow on the Plex-compatible API, and whatever
/// `Policy.IsAdministrator` says to activity monitors.
pub(crate) fn this_apis(user: AuthUser) -> AuthUser {
    AuthUser { is_admin: false, ..user }
}

/// The first of `names` in a query string, matched in any case.
fn query_value(query: Option<&str>, names: &[&str]) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        names
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            .then(|| crate::util::percent_decode(value, true))
            .filter(|v| !v.is_empty())
    })
}

/// The caller: a token for other apps, which is the only kind this API
/// takes. Pley's own (a session's, an app's) are refused, so a client given
/// one can't reach Pley's own API through it.
///
/// A `userId` in the query must be the caller's, whatever is asked for:
/// tools that go through a server's accounts with one token would take the
/// caller's titles and watch state for everyone's.
pub struct EmbyUser {
    pub user: AuthUser,
    pub client: Client,
}

impl FromRequestParts<AppState> for EmbyUser {
    type Rejection = EmbyError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let client = Client::of(&parts.headers);
        let token = request_token(parts, &client).ok_or(EmbyError::Unauthorized)?;
        if !token.starts_with(compatibility::PREFIX) {
            return Err(EmbyError::Unauthorized);
        }
        let Ok(crate::auth::ClientIp(ip)) = crate::auth::ClientIp::from_request_parts(parts, state).await;
        let user_agent = parts.headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let used = UsedFrom { ip, user_agent };
        let user = state.auth.validate_compatibility(&token, Some(&used)).await.ok_or(EmbyError::Unauthorized)?;
        crate::traffic::name(&parts.extensions, &user.username, || client.shown_device().unwrap_or_default());
        let emby = parts.extensions.get::<Arc<Emby>>().cloned();
        let emby = emby.ok_or_else(|| anyhow::anyhow!("the API's ids are not at hand"))?;
        // Read as the endpoints read it, so that none sees another one.
        let query = Q::from_request_parts(parts, state).await?;
        emby.for_the_caller(&user, query.get("userId"))?;
        Ok(EmbyUser { user: this_apis(user), client })
    }
}

/// A caller that changes what only administrators change in Pley
/// (collections, metadata): a token that may manage libraries (`manage`),
/// on an account that is an administrator now, as on the Plex-compatible
/// API. It acts with an administrator's rights for that change alone, and
/// `Policy.IsAdministrator` (which `activity` sets) has no part in it.
pub struct EmbyManager(pub AuthUser);

impl FromRequestParts<AppState> for EmbyManager {
    type Rejection = EmbyError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let EmbyUser { user, .. } = EmbyUser::from_request_parts(parts, state).await?;
        Ok(EmbyManager(manager(user)?))
    }
}

/// The caller as [`EmbyManager`] takes it: `403` without `manage`.
pub(crate) fn manager(user: AuthUser) -> EmbyResult<AuthUser> {
    if !user.compatibility_allows(compatibility::Scope::Manage) {
        return Err(EmbyError::Forbidden);
    }
    Ok(AuthUser { is_admin: true, ..user })
}

/// The client as it names itself, signed in or not.
pub struct ClientOf(pub Client);

impl<S: Send + Sync> FromRequestParts<S> for ClientOf {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(ClientOf(Client::of(&parts.headers)))
    }
}

/// Query parameters, their names in any case, as Emby reads them
/// (`parentId`, `ParentId`).
#[derive(Debug, Clone, Default)]
pub struct Q(Vec<(String, String)>);

/// The most parameters a request is read with, and the longest value.
const MAX_PARAMS: usize = 100;
const MAX_PARAM_CHARS: usize = 4096;

impl Q {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }

    /// A list: values separated by commas or `|`, or the parameter repeated,
    /// as clients write them.
    pub fn list(&self, name: &str) -> Vec<String> {
        self.0
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .flat_map(|(_, v)| v.split([',', '|']))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    pub fn flag(&self, name: &str) -> Option<bool> {
        self.get(name).map(|v| v.eq_ignore_ascii_case("true") || v == "1")
    }

    pub fn number(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(|v| v.trim().parse().ok())
    }

    #[cfg(test)]
    pub fn of(pairs: &[(&str, &str)]) -> Q {
        Q(pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect())
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Q {
    type Rejection = EmbyError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let pairs = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&parts.uri)
            .map_err(|_| EmbyError::BadRequest("invalid query string".into()))?
            .0;
        if pairs.len() > MAX_PARAMS || pairs.iter().any(|(k, v)| k.len() + v.len() > MAX_PARAM_CHARS) {
            return Err(EmbyError::BadRequest("too many or too long parameters".into()));
        }
        Ok(Q(pairs))
    }
}

/// A request's JSON body, its keys read in any case as Emby reads them
/// (`{"username","pw"}` and `{"Username","Pw"}` alike). An empty or broken
/// body is an empty object.
pub struct Body(pub serde_json::Value);

impl Body {
    pub fn get(&self, name: &str) -> Option<&serde_json::Value> {
        field(&self.0, name)
    }

    pub fn str(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(|v| v.as_str())
    }

    /// A number, sent as one or as a string.
    pub fn number(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
    }

    /// A boolean, sent as one or as a string (`"True"`).
    pub fn flag(&self, name: &str) -> Option<bool> {
        self.get(name).and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s.eq_ignore_ascii_case("true"))))
    }
}

/// A key of a JSON object, in any case.
pub fn field<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    value.as_object()?.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v).filter(|v| !v.is_null())
}

impl<S: Send + Sync> axum::extract::FromRequest<S> for Body {
    type Rejection = EmbyError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|_| EmbyError::BadRequest("the body is too big".into()))?;
        Ok(Body(serde_json::from_slice(&bytes).unwrap_or_else(|_| serde_json::Value::Object(Default::default()))))
    }
}

/// Emby's list answer.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueryResult<T> {
    pub items: Vec<T>,
    pub total_record_count: usize,
    pub start_index: usize,
}

// ------------------------------------------------------------------ the API

/// What every handler shares.
pub struct Emby {
    pub ids: ids::Ids,
    /// The server's id as Emby writes ids: 32 hexadecimal characters.
    pub server_id: String,
}

impl Emby {
    /// `None` while the server can't use its `secret.key`, from which the ids'
    /// key derives: the API then answers that it is unavailable.
    fn new(state: &AppState) -> Option<Arc<Self>> {
        let secret = crate::two_step::load_key(&state.config.data_dir.join(crate::two_step::KEY_FILE)).ok()?;
        let server_id = state.identity.id.chars().take(32).collect();
        Some(Arc::new(Emby { ids: ids::Ids::new(&secret), server_id }))
    }

    /// A `userId` must be the caller's own: nothing here answers or acts for
    /// another account. Without one, or with the empty GUID, it is the
    /// caller's, as in Emby.
    fn for_the_caller(&self, user: &AuthUser, id: Option<&str>) -> EmbyResult<()> {
        let named = id.filter(|id| !id.bytes().all(|b| matches!(b, b'0' | b'-')));
        if named.is_some_and(|id| self.ids.number(ids::Kind::User, id) != Some(user.id)) {
            return Err(EmbyError::NotTheCaller);
        }
        Ok(())
    }
}

/// The API as a service: paths are made lowercase before routing.
pub type Service = MapRequest<Router, fn(Request) -> Request>;

pub fn service(state: AppState) -> Service {
    let router = match Emby::new(&state) {
        Some(emby) => router(state, emby),
        None => Router::new().fallback(|| async {
            EmbyError::Unavailable(format!(
                "the Emby-compatible API needs the server's {}, which it can't use (its log says why)",
                crate::two_step::KEY_FILE
            ))
        }),
    };
    tower::ServiceBuilder::new()
        .map_request(normalize as fn(Request) -> Request)
        .service(router.layer(crate::api::no_index()))
}

fn router(state: AppState, emby: Arc<Emby>) -> Router {
    let api = || {
        Router::new()
            .merge(system::routes())
            .merge(users::routes())
            .merge(editing::routes())
            .merge(items::routes())
            .merge(lists::routes())
            .merge(playback::routes())
            .merge(subtitles::routes())
            .merge(socket::routes())
    };
    Router::new()
        // Emby's apps address the API under `/emby`, and its SDKs build
        // every path from there. Emby also answers its paths at the root,
        // which some tools (MoviePilot) ask for; a port of its own serves
        // both, while Pley's port sends only the paths the web app doesn't
        // use to it [`is_this_apis_path`].
        .nest("/emby", api())
        .merge(api())
        // The socket is the one exception: `/embywebsocket` sits beside
        // `/emby`.
        .route("/embywebsocket", axum::routing::get(socket::socket))
        .fallback(|| async { EmbyError::NotFound })
        .layer(axum::middleware::from_fn(headers))
        // Requests' JSON bodies are small: sign-ins, reports, device profiles.
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024))
        .layer(axum::Extension(emby))
        .layer(axum::Extension(Arc::new(playback::Streams::default())))
        .with_state(state)
}

/// Emby's paths are case-insensitive, and clients write them both ways
/// (`/Items`, `/videos/…`): they are routed in lowercase, a trailing slash
/// left out.
fn normalize(mut req: Request) -> Request {
    let path = req.uri().path();
    let mut fixed = path.to_ascii_lowercase();
    while fixed.len() > 1 && fixed.ends_with('/') {
        fixed.pop();
    }
    if fixed == path {
        return req;
    }
    let path_and_query = match req.uri().query() {
        Some(query) => format!("{fixed}?{query}"),
        None => fixed,
    };
    if let Ok(pq) = axum::http::uri::PathAndQuery::try_from(path_and_query) {
        let mut parts = req.uri().clone().into_parts();
        parts.path_and_query = Some(pq);
        if let Ok(uri) = Uri::from_parts(parts) {
            *req.uri_mut() = uri;
        }
    }
    req
}

/// Answers are data and media, never pages.
async fn headers(request: Request, next: Next) -> Response {
    let (method, uri) = (request.method().clone(), request.uri().clone());
    let mut response = next.run(request).await;
    // What apps ask for that isn't here, or isn't theirs: what to look at
    // when one misbehaves. Tokens and media source ids are left out.
    if response.status().is_client_error() {
        tracing::debug!("Emby API {method} {}: {}", crate::api::loggable_uri(&uri), response.status());
    }
    let headers = response.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; sandbox"),
    );
    headers.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-cache"));
    response
}

/// Serves the API on a port of its own.
pub async fn serve(
    state: AppState,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    if let Ok(addr) = listener.local_addr() {
        tracing::info!("Emby-compatible API listening on http://{}", display_addr(addr));
    }
    crate::http::serve(listener, service(state), shutdown).await;
}

fn display_addr(addr: SocketAddr) -> String {
    if addr.ip().is_unspecified() { format!("localhost:{}", addr.port()) } else { addr.to_string() }
}

// ------------------------------------------------------------------ on pley's port

/// The API on Pley's own port, in front of the web app and its API: see
/// [`on_web_port`].
#[derive(Clone)]
pub struct OnWebPort {
    state: AppState,
    service: Service,
}

impl OnWebPort {
    pub fn new(state: &AppState) -> Self {
        Self { state: state.clone(), service: service(state.clone()) }
    }
}

fn first_segment(path: &str) -> String {
    path.trim_start_matches('/').split('/').next().unwrap_or_default().to_ascii_lowercase()
}

/// The families of Emby's paths (their first segment), which Emby answers
/// at the root too. Some share their name with a page of Pley's web app;
/// those go to this API only when the request carries an Emby token
/// ([`names_emby`]).
const ROOT_FAMILIES: &[&str] = &[
    "system",
    "users",
    "userimage",
    "sessions",
    "displaypreferences",
    "userviews",
    "library",
    "items",
    "shows",
    "videos",
    "audio",
    "genres",
    "musicgenres",
    "artists",
    "studios",
    "years",
    "tags",
    "persons",
    "search",
    "userplayeditems",
    "userfavoriteitems",
    "useritems",
    "playlists",
    "collections",
    "mediasegments",
    "playback",
    "branding",
    "quickconnect",
    "plugins",
    "packages",
    "localization",
    "socket",
];

/// Families whose first segment is also a page of Pley's web app: the web
/// app's request has no Emby token, while Emby's clients send one.
const WEB_PAGE_FAMILIES: &[&str] = &["library", "search", "playlists"];

/// Whether `request` names itself this API's: an Emby token in a header or
/// the query. Browsers asking for the web app never send one.
fn names_emby(request: &Request) -> bool {
    Client::of(request.headers()).token.is_some()
        || query_value(request.uri().query(), &["api_key", "apikey"]).is_some()
}

/// Whether `request` is this API's: everything under `/emby`, the socket
/// beside it, and Emby's root paths on a port that serves nothing else.
///
/// On Pley's port, Emby's root paths are shared with the web app ([`WEB_PAGE_FAMILIES`]):
/// those are this API's only when the request carries an Emby token. A
/// request that names itself the Plex-compatible API's is left to it, as
/// some of their root paths meet (`/system`, `/library`).
fn is_this_apis_path(request: &Request) -> bool {
    let path = request.uri().path();
    let first = first_segment(path);
    if first == "emby" || path.eq_ignore_ascii_case("/embywebsocket") {
        return true;
    }
    if crate::plex::names_itself(request) || !ROOT_FAMILIES.contains(&first.as_str()) {
        return false;
    }
    !WEB_PAGE_FAMILIES.contains(&first.as_str()) || names_emby(request)
}

/// While the API answers on Pley's port, its requests go to it and the
/// rest to Pley ([`is_this_apis_path`]).
pub async fn on_web_port(State(api): State<OnWebPort>, request: Request, next: Next) -> Response {
    if !api.state.network.emby_on_web() {
        return next.run(request).await;
    }
    if is_this_apis_path(&request) {
        let Ok(response) = api.service.oneshot(request).await;
        return response;
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_clients_say_of_themselves() {
        let client = Client::parse(
            r#"MediaBrowser Client="Emby%20Windows", Device="Desk, upstairs", DeviceId="abc", Version="1.2", Token="pley_ct_x""#,
        )
        .unwrap();
        assert_eq!(client.client.as_deref(), Some("Emby Windows"));
        assert_eq!(client.device.as_deref(), Some("Desk, upstairs"), "commas inside quotes");
        assert_eq!(client.device_id.as_deref(), Some("abc"));
        assert_eq!(client.token.as_deref(), Some("pley_ct_x"));
        assert_eq!(client.token_name(), "Emby Windows on Desk, upstairs");

        let emby =
            Client::parse("Emby UserId=\"\", Client=\"Kodi\", Device=\"LibreELEC\", DeviceId=\"1\", Version=\"1\"");
        assert_eq!(emby.unwrap().client.as_deref(), Some("Kodi"));
        assert!(Client::parse("Bearer abc").is_none());
        let long = format!("MediaBrowser Client=\"{}\"", "x".repeat(MAX_HEADER_VALUE + 1));
        assert_eq!(Client::parse(&long).unwrap().client, None, "too long: left out");

        let mut headers = HeaderMap::new();
        headers.insert("x-emby-token", HeaderValue::from_static("pley_ct_y"));
        assert_eq!(Client::of(&headers).token.as_deref(), Some("pley_ct_y"));
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("pley_ct_y"));
        assert_eq!(Client::of(&headers).token.as_deref(), Some("pley_ct_y"), "X-Api-Key");
        assert_eq!(query_value(Some("a=1&ApiKey=pley_ct_z"), &["api_key", "apikey"]).as_deref(), Some("pley_ct_z"));
        assert_eq!(query_value(Some("api_key="), &["api_key"]), None);
    }

    #[test]
    fn its_paths_are_under_emby_and_at_the_root() {
        let request = |uri: &str, headers: &[(&str, &str)]| {
            let mut request = Request::builder().uri(uri);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            request.body(axum::body::Body::empty()).unwrap()
        };
        for path in ["/emby/System/Info/Public", "/EMBY/Items/abc/Images/Primary", "/embywebsocket"] {
            assert!(is_this_apis_path(&request(path, &[])), "{path}");
        }
        for path in ["/System/Info/Public", "/Items", "/Users/Me", "/socket", "/Items/abc/Images/Primary"] {
            assert!(is_this_apis_path(&request(path, &[])), "{path}: Emby's at the root");
        }
        for path in ["/", "/library/3", "/search?q=x", "/playlists", "/api/health", "/assets/x.js"] {
            assert!(!is_this_apis_path(&request(path, &[])), "{path}: the web app's");
        }
        for path in ["/library/3", "/search?q=x", "/playlists"] {
            assert!(is_this_apis_path(&request(path, &[("x-emby-token", "pley_ct_x")])), "{path}: Emby's");
        }
        for path in ["/library/3", "/playlists"] {
            assert!(is_this_apis_path(&request(&format!("{path}?api_key=pley_ct_x"), &[])), "{path}: api_key");
        }
        for path in ["/system", "/library", "/audio"] {
            assert!(!is_this_apis_path(&request(path, &[("x-plex-token", "pley_ct_x")])), "{path}: Plex named itself");
        }
    }

    #[test]
    fn paths_are_routed_in_lowercase() {
        let request =
            || Request::builder().uri("/emby/Users/AuthenticateByName/?x=Y").body(axum::body::Body::empty()).unwrap();
        let fixed = normalize(request());
        assert_eq!(fixed.uri(), "/emby/users/authenticatebyname?x=Y");
    }
}

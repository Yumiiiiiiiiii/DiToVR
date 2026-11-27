//! Bounded, asynchronous Discord CDN avatar cache shared by both overlay routes.
use std::{
    collections::HashMap,
    io::Cursor,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{watch, Semaphore};

const CAPACITY: usize = 64;
/// Limit for each HTTP request (member lookup, image, fallback image).
const REQUEST_TIMEOUT: Duration = Duration::from_millis(800);
/// Bound for the whole chain. It outlasts the 800 ms card-update window so that a
/// late result is still cached for the sender's next notification.
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
const SUCCESS_TTL: Duration = Duration::from_secs(600);
const FAILURE_TTL: Duration = Duration::from_secs(30);
const MAX_BYTES: usize = 256 * 1024;
const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(5);
/// The pause is shared by every sender, so one header must not disable lookups for long.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);

fn retry_delay(header: Option<&str>) -> Duration {
    header
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map_or(DEFAULT_RETRY_DELAY, |seconds| {
            Duration::from_secs_f64(seconds.min(MAX_RETRY_DELAY.as_secs_f64()))
        })
}

#[derive(Clone, Debug)]
pub(super) enum Status {
    Pending,
    Ready(Profile),
    Failed,
}

#[derive(Clone, Debug)]
pub(super) struct Profile {
    pub(super) bytes: Option<Arc<Vec<u8>>>,
    pub(super) nickname: Option<String>,
    pub(super) completed: Instant,
    /// `guild`, `global` or `default`. Safe to trace: carries no identity.
    pub(super) icon_source: &'static str,
    pub(super) fetch_ms: u128,
}

#[derive(Clone)]
pub(crate) struct BotRequest {
    pub(crate) guild: String,
    pub(crate) user: String,
    pub(crate) token: String,
    pub(crate) nick_missing: bool,
    pub(crate) avatar_missing: bool,
}

/// Where lookups go and which image URLs may be requested. The product only uses
/// [`Endpoints::discord`]; tests point the same code at a loopback server.
struct Endpoints {
    api: String,
    cdn: String,
    allowed: fn(&str) -> bool,
}

impl Endpoints {
    fn discord() -> Self {
        Self {
            api: "https://discord.com/api/v10".into(),
            cdn: "https://cdn.discordapp.com".into(),
            allowed,
        }
    }
}

/// Settles a pending lookup even if its task panics or is dropped, so that the
/// entry can never occupy cache capacity as in flight forever.
struct Completion(watch::Sender<Status>);

impl Completion {
    fn finish(&self, status: Status) {
        self.0.send_replace(status);
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        self.0.send_if_modified(|status| {
            let pending = matches!(status, Status::Pending);
            if pending {
                *status = Status::Failed;
            }
            pending
        });
    }
}

/// Lookups that differ in the fields REST may fill must not share a result.
fn cache_key(url: &str, fallback: &str, bot: Option<&BotRequest>) -> String {
    match bot {
        Some(bot) => format!(
            "{}:{}:{}:{}:{url}:{fallback}",
            bot.guild, bot.user, bot.nick_missing, bot.avatar_missing
        ),
        None => format!("{url}:{fallback}"),
    }
}

struct Entry {
    receiver: watch::Receiver<Status>,
    expires: Instant,
}

fn insert_bounded(entries: &mut HashMap<String, Entry>, key: String, entry: Entry) -> bool {
    if entries.len() >= CAPACITY {
        if let Some(oldest) = entries
            .iter()
            .filter(|(_, item)| !matches!(*item.receiver.borrow(), Status::Pending))
            .min_by_key(|(_, item)| item.expires)
            .map(|(key, _)| key.clone())
        {
            entries.remove(&oldest);
        } else {
            return false;
        }
    }
    entries.insert(key, entry);
    true
}

pub(super) struct AvatarCache {
    client: reqwest::Client,
    entries: Mutex<HashMap<String, Entry>>,
    limiter: Arc<Semaphore>,
    retry_after: Mutex<Option<Instant>>,
    endpoints: Endpoints,
}

impl AvatarCache {
    pub(super) fn new() -> Result<Arc<Self>, reqwest::Error> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Arc::new(Self::with(client, Endpoints::discord())))
    }

    fn with(client: reqwest::Client, endpoints: Endpoints) -> Self {
        Self {
            client,
            entries: Mutex::new(HashMap::new()),
            limiter: Arc::new(Semaphore::new(8)),
            retry_after: Mutex::new(None),
            endpoints,
        }
    }

    pub(super) fn request(
        self: &Arc<Self>,
        url: &str,
        fallback: &str,
        bot: Option<BotRequest>,
    ) -> Option<(watch::Receiver<Status>, bool)> {
        if cfg!(test) {
            return None;
        }
        self.request_with_endpoints(url, fallback, bot)
    }

    fn request_with_endpoints(
        self: &Arc<Self>,
        url: &str,
        fallback: &str,
        bot: Option<BotRequest>,
    ) -> Option<(watch::Receiver<Status>, bool)> {
        let allowed = self.endpoints.allowed;
        if !allowed(url) && bot.is_none() {
            return None;
        }
        let normalized = if allowed(url) {
            let mut parsed = reqwest::Url::parse(url).ok()?;
            parsed.set_query(Some("size=64"));
            parsed.to_string()
        } else {
            String::new()
        };
        let url = normalized.as_str();
        let key = cache_key(url, fallback, bot.as_ref());
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let now = Instant::now();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries.retain(|_, entry| {
            entry.expires > now || matches!(*entry.receiver.borrow(), Status::Pending)
        });
        if let Some(entry) = entries.get(&key) {
            super::overlay_trace::log(|| "avatar_fetch cache_hit=true".into());
            return Some((entry.receiver.clone(), true));
        }
        let (sender, receiver) = watch::channel(Status::Pending);
        let completion = Completion(sender);
        if !insert_bounded(
            &mut entries,
            key.clone(),
            Entry {
                receiver: receiver.clone(),
                expires: now + FAILURE_TTL,
            },
        ) {
            return None;
        }
        drop(entries);
        let cache = Arc::clone(self);
        let url = url.to_string();
        let fallback = if allowed(fallback) {
            let mut parsed = reqwest::Url::parse(fallback).ok()?;
            parsed.set_query(Some("size=64"));
            parsed.to_string()
        } else {
            String::new()
        };
        handle.spawn(async move {
            let started = Instant::now();
            let mut member_lookup = "none";
            let result = tokio::time::timeout(
                FETCH_TIMEOUT,
                cache.resolve(url, &fallback, bot, started, &mut member_lookup),
            )
            .await
            .ok()
            .flatten();
            let success = result.is_some();
            let icon_source = result
                .as_ref()
                .map_or("default", |profile| profile.icon_source);
            let now = Instant::now();
            let ttl = entry_ttl(success, member_lookup, cache.rate_limit_remaining(now));
            {
                let mut entries = cache
                    .entries
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if let Some(entry) = entries.get_mut(&key) {
                    entry.expires = now + ttl;
                }
            }
            completion.finish(result.map_or(Status::Failed, Status::Ready));
            super::overlay_trace::log(|| {
                format!(
                    "avatar_fetch success={success} icon_source={icon_source} member_lookup={member_lookup} fetch_ms={} cache_hit=false",
                    started.elapsed().as_millis()
                )
            });
        });
        Some((receiver, false))
    }

    fn rate_limit_remaining(&self, now: Instant) -> Option<Duration> {
        self.retry_after
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .and_then(|until| until.checked_duration_since(now))
    }

    /// Optional member lookup, then the image, then the global image as a fallback.
    async fn resolve(
        &self,
        mut url: String,
        fallback: &str,
        bot: Option<BotRequest>,
        started: Instant,
        member_lookup: &mut &'static str,
    ) -> Option<Profile> {
        let _permit = self.limiter.acquire().await.ok()?;
        let mut nickname = None;
        if let Some(bot) = bot {
            let (outcome, member) = self.member(&bot).await;
            *member_lookup = outcome;
            if let Some(member) = member {
                let field = |key: &str| {
                    member
                        .get(key)
                        .and_then(|v| v.as_str())
                        .filter(|v| !v.is_empty())
                };
                if bot.nick_missing {
                    nickname = field("nick").map(str::to_owned);
                }
                let hash = field("avatar")
                    .filter(|v| v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'));
                if let Some(hash) = hash.filter(|_| bot.avatar_missing) {
                    url = format!(
                        "{}/guilds/{}/users/{}/avatars/{hash}.png?size=64",
                        self.endpoints.cdn, bot.guild, bot.user
                    );
                }
            }
        }
        let mut icon_source = if url.contains("/guilds/") {
            "guild"
        } else {
            "global"
        };
        let mut bytes = self.download_png(&url).await;
        if bytes.is_none() && fallback != url {
            bytes = self.download_png(fallback).await;
            icon_source = "global";
        }
        if bytes.is_none() {
            icon_source = "default";
        }
        if nickname.is_none() && bytes.is_none() {
            return None;
        }
        Some(Profile {
            bytes,
            nickname,
            completed: Instant::now(),
            icon_source,
            fetch_ms: started.elapsed().as_millis(),
        })
    }

    /// Returns the traceable outcome and, on success, the member object.
    async fn member(&self, bot: &BotRequest) -> (&'static str, Option<serde_json::Value>) {
        let blocked = self
            .retry_after
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some_and(|until| Instant::now() < until);
        if blocked {
            return ("rate-limited", None);
        }
        let Ok(mut authorization) =
            reqwest::header::HeaderValue::from_str(&format!("Bot {}", bot.token))
        else {
            return ("failed", None);
        };
        authorization.set_sensitive(true);
        let request = self
            .client
            .get(format!(
                "{}/guilds/{}/members/{}",
                self.endpoints.api, bot.guild, bot.user
            ))
            .timeout(REQUEST_TIMEOUT)
            .header(reqwest::header::AUTHORIZATION, authorization);
        let Ok(response) = request.send().await else {
            return ("failed", None);
        };
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let delay = retry_delay(
                response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
            );
            *self
                .retry_after
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(Instant::now() + delay);
            return ("rate-limited", None);
        }
        if !response.status().is_success() {
            return ("failed", None);
        }
        match read_member(response).await {
            Some(member) if member.is_object() => ("ok", Some(member)),
            _ => ("failed", None),
        }
    }

    async fn download_png(&self, url: &str) -> Option<Arc<Vec<u8>>> {
        if !(self.endpoints.allowed)(url) {
            return None;
        }
        fetch_png(&self.client, url).await
    }
}

async fn read_member(mut response: reqwest::Response) -> Option<serde_json::Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > 65536 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

/// A failed image or member lookup is retried after the shorter lifetime,
/// except while member lookups are paused for a longer rate-limit window.
fn entry_ttl(
    success: bool,
    member_lookup: &str,
    rate_limit_remaining: Option<Duration>,
) -> Duration {
    if success && matches!(member_lookup, "none" | "ok") {
        SUCCESS_TTL
    } else if success && member_lookup == "rate-limited" {
        rate_limit_remaining.map_or(FAILURE_TTL, |remaining| remaining.max(FAILURE_TTL))
    } else {
        FAILURE_TTL
    }
}

/// Only reached through [`AvatarCache::download_png`], which enforces the host rule.
async fn fetch_png(client: &reqwest::Client, url: &str) -> Option<Arc<Vec<u8>>> {
    let mut response = client.get(url).timeout(REQUEST_TIMEOUT).send().await.ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|n| n > MAX_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    valid_png(&bytes).then(|| Arc::new(bytes))
}

pub(super) fn allowed(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("cdn.discordapp.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path().ends_with(".png")
    })
}

fn valid_png(bytes: &[u8]) -> bool {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let Ok(mut reader) = decoder.read_info() else {
        return false;
    };
    let info = reader.info();
    if info.width == 0 || info.height == 0 || info.width > 256 || info.height > 256 {
        return false;
    }
    let Some(size) = reader
        .output_buffer_size()
        .filter(|size| *size <= 256 * 256 * 8)
    else {
        return false;
    };
    let mut output = vec![0; size];
    reader.next_frame(&mut output).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restricts_hosts_and_rejects_invalid_png() {
        assert!(allowed(
            "https://cdn.discordapp.com/avatars/123/abc.png?size=64"
        ));
        for url in [
            "http://cdn.discordapp.com/a.png",
            "https://cdn.discordapp.com.evil.test/a.png",
            "https://media.discordapp.net/a.png",
            "https://cdn.discordapp.com/a.gif",
            "https://user@cdn.discordapp.com/a.png",
        ] {
            assert!(!allowed(url));
        }
        assert!(!valid_png(b"not a png"));
    }

    #[test]
    fn cache_capacity_evicts_earliest_expiry() {
        let mut entries = HashMap::new();
        let now = Instant::now();
        for index in 0..=CAPACITY {
            let (_tx, receiver) = watch::channel(Status::Failed);
            assert!(insert_bounded(
                &mut entries,
                index.to_string(),
                Entry {
                    receiver,
                    expires: now + Duration::from_secs(index as u64),
                },
            ));
        }
        assert_eq!(entries.len(), CAPACITY);
        assert!(!entries.contains_key("0"));
        assert!(entries.contains_key(&CAPACITY.to_string()));
    }

    #[test]
    fn cache_does_not_evict_inflight_requests() {
        let mut entries = HashMap::new();
        let mut senders = Vec::new();
        for index in 0..CAPACITY {
            let (tx, receiver) = watch::channel(Status::Pending);
            senders.push(tx);
            assert!(insert_bounded(
                &mut entries,
                index.to_string(),
                Entry {
                    receiver,
                    expires: Instant::now() + FAILURE_TTL
                }
            ));
        }
        let (_tx, receiver) = watch::channel(Status::Pending);
        assert!(!insert_bounded(
            &mut entries,
            "overflow".into(),
            Entry {
                receiver,
                expires: Instant::now() + FAILURE_TTL
            }
        ));
        assert_eq!(entries.len(), CAPACITY);
        assert_eq!(senders.len(), CAPACITY);
    }

    #[test]
    fn retry_after_supports_fractional_values_and_bounds_invalid_headers() {
        assert_eq!(retry_delay(Some("1.5")), Duration::from_millis(1500));
        assert_eq!(retry_delay(Some("299")), Duration::from_secs(299));
        for huge in ["999", "315360000", "1e300"] {
            assert_eq!(retry_delay(Some(huge)), MAX_RETRY_DELAY);
        }
        for invalid in [None, Some("NaN"), Some("inf"), Some("-1"), Some("soon")] {
            assert_eq!(retry_delay(invalid), DEFAULT_RETRY_DELAY);
        }
    }

    #[test]
    fn failed_lookups_expire_sooner_than_complete_results() {
        assert_eq!(entry_ttl(true, "none", None), SUCCESS_TTL);
        assert_eq!(entry_ttl(true, "ok", None), SUCCESS_TTL);
        assert_eq!(entry_ttl(true, "failed", None), FAILURE_TTL);
        assert_eq!(entry_ttl(true, "rate-limited", None), FAILURE_TTL);
        assert_eq!(
            entry_ttl(true, "rate-limited", Some(Duration::from_secs(5))),
            FAILURE_TTL
        );
        assert_eq!(
            entry_ttl(true, "rate-limited", Some(Duration::from_secs(180))),
            Duration::from_secs(180)
        );
        assert_eq!(
            entry_ttl(false, "rate-limited", Some(Duration::from_secs(180))),
            FAILURE_TTL
        );
        assert_eq!(entry_ttl(false, "none", None), FAILURE_TTL);
    }

    /// Serves one canned response on loopback. `None` accepts and never answers.
    async fn serve_once(response: Option<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/a.png", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await;
            match response {
                Some(body) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                }
                None => tokio::time::sleep(Duration::from_secs(10)).await,
            }
        });
        url
    }

    #[tokio::test]
    async fn fetch_accepts_png_and_rejects_oversize_broken_and_stalled_responses() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[1, 2, 3, 255]).unwrap();
        }
        let url = serve_once(Some(png.clone())).await;
        assert_eq!(*fetch_png(&client, &url).await.unwrap(), png);
        let mut oversize = png.clone();
        oversize.resize(MAX_BYTES + 1, 0);
        let url = serve_once(Some(oversize)).await;
        assert!(fetch_png(&client, &url).await.is_none());
        let url = serve_once(Some(b"not a png".to_vec())).await;
        assert!(fetch_png(&client, &url).await.is_none());
        let url = serve_once(None).await;
        let started = Instant::now();
        assert!(fetch_png(&client, &url).await.is_none());
        assert!(started.elapsed() >= REQUEST_TIMEOUT);
        assert!(started.elapsed() < FETCH_TIMEOUT);
        // The product endpoints refuse the loopback host before any request.
        let product = AvatarCache::with(client, Endpoints::discord());
        assert!(product.download_png(&url).await.is_none());
    }

    fn bot(nick_missing: bool, avatar_missing: bool) -> BotRequest {
        BotRequest {
            guild: "1".into(),
            user: "2".into(),
            token: "test-only-token".into(),
            nick_missing,
            avatar_missing,
        }
    }

    #[test]
    fn cache_key_separates_lookups_by_missing_fields() {
        let mut keys: Vec<_> = [(false, true), (true, false), (true, true)]
            .into_iter()
            .map(|(nick, avatar)| cache_key("u", "f", Some(&bot(nick, avatar))))
            .collect();
        keys.push(cache_key("u", "f", None));
        assert!(keys.iter().all(|key| !key.contains("test-only-token")));
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 4);
    }

    #[tokio::test]
    async fn abandoned_or_panicked_lookups_stop_being_pending() {
        let (sender, receiver) = watch::channel(Status::Pending);
        drop(Completion(sender));
        assert!(matches!(*receiver.borrow(), Status::Failed));

        let (sender, receiver) = watch::channel(Status::Pending);
        let completion = Completion(sender);
        let task = tokio::spawn(async move {
            let _completion = completion;
            panic!("expected test panic");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert!(matches!(*receiver.borrow(), Status::Failed));

        // A delivered result is not overwritten when the guard is dropped.
        let (sender, receiver) = watch::channel(Status::Pending);
        let completion = Completion(sender);
        completion.finish(Status::Ready(Profile {
            bytes: None,
            nickname: None,
            completed: Instant::now(),
            icon_source: "default",
            fetch_ms: 0,
        }));
        drop(completion);
        assert!(matches!(*receiver.borrow(), Status::Ready(_)));
    }

    /// Request paths and whether each carried an Authorization header.
    type Requests = Arc<Mutex<Vec<(String, bool)>>>;

    /// Loopback stand-in for the API and the CDN. Unknown paths answer 404.
    async fn serve_routes(
        routes: Vec<(&'static str, &'static str, Vec<u8>)>,
    ) -> (Arc<AvatarCache>, String, Requests) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Requests::default();
        let seen = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let target = request.split_whitespace().nth(1).unwrap_or_default();
                let path = target.split('?').next().unwrap_or_default().to_string();
                let authorized = request.to_ascii_lowercase().contains("\r\nauthorization:");
                seen.lock().unwrap().push((path.clone(), authorized));
                let (status, body) = routes
                    .iter()
                    .find(|route| route.0 == path)
                    .map_or(("404 Not Found", Vec::new()), |route| {
                        (route.1, route.2.clone())
                    });
                // `retry-after` is only read for 429 responses.
                let head = format!(
                    "HTTP/1.1 {status}\r\nretry-after: 999999\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });
        let cache = AvatarCache::with(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            Endpoints {
                api: format!("{base}/api"),
                cdn: base.clone(),
                allowed: |url| url.starts_with("http://127.0.0.1:"),
            },
        );
        (Arc::new(cache), base, requests)
    }

    fn pixel(value: u8) -> Vec<u8> {
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[value, 0, 0, 255]).unwrap();
        }
        png
    }

    const MEMBER: &str = "/api/guilds/1/members/2";
    const GUILD_IMAGE: &str = "/guilds/1/users/2/avatars/abc.png";
    const GLOBAL_IMAGE: &str = "/global.png";

    async fn resolve(
        cache: &AvatarCache,
        base: &str,
        bot: BotRequest,
    ) -> (Option<Profile>, &'static str) {
        let global = format!("{base}{GLOBAL_IMAGE}");
        let mut outcome = "none";
        let profile = cache
            .resolve(
                global.clone(),
                &global,
                Some(bot),
                Instant::now(),
                &mut outcome,
            )
            .await;
        (profile, outcome)
    }

    #[tokio::test]
    async fn member_json_supplies_only_the_missing_fields() {
        let (cache, base, requests) = serve_routes(vec![
            (
                MEMBER,
                "200 OK",
                br#"{"nick":"server","avatar":"abc"}"#.to_vec(),
            ),
            (GUILD_IMAGE, "200 OK", pixel(1)),
            (GLOBAL_IMAGE, "200 OK", pixel(2)),
        ])
        .await;
        let (profile, outcome) = resolve(&cache, &base, bot(true, true)).await;
        let profile = profile.unwrap();
        assert_eq!((outcome, profile.icon_source), ("ok", "guild"));
        assert_eq!(profile.nickname.as_deref(), Some("server"));
        assert_eq!(*profile.bytes.unwrap(), pixel(1));
        // The token goes to the API only, never to an image request.
        assert_eq!(
            *requests.lock().unwrap(),
            [(MEMBER.to_string(), true), (GUILD_IMAGE.to_string(), false)]
        );

        let (profile, _) = resolve(&cache, &base, bot(false, true)).await;
        assert!(profile.unwrap().nickname.is_none());
        let (profile, _) = resolve(&cache, &base, bot(true, false)).await;
        let profile = profile.unwrap();
        assert_eq!(profile.icon_source, "global");
        assert_eq!(profile.nickname.as_deref(), Some("server"));
    }

    #[tokio::test]
    async fn member_without_fields_or_with_bad_responses_uses_the_global_image() {
        for (status, body, expected) in [
            ("200 OK", r#"{"nick":null,"avatar":null}"#, "ok"),
            ("200 OK", "{}", "ok"),
            ("200 OK", r#"{"avatar":"../escape"}"#, "ok"),
            ("200 OK", "not json", "failed"),
            ("200 OK", "[]", "failed"),
            ("404 Not Found", r#"{"nick":"ignored"}"#, "failed"),
        ] {
            let (cache, base, _) = serve_routes(vec![
                (MEMBER, status, body.as_bytes().to_vec()),
                (GLOBAL_IMAGE, "200 OK", pixel(2)),
            ])
            .await;
            let (profile, outcome) = resolve(&cache, &base, bot(true, true)).await;
            let profile = profile.unwrap();
            assert_eq!(
                (outcome, profile.icon_source),
                (expected, "global"),
                "{body}"
            );
            assert!(profile.nickname.is_none());
        }
    }

    #[tokio::test]
    async fn missing_guild_image_falls_back_to_the_global_image() {
        let (cache, base, requests) = serve_routes(vec![
            (MEMBER, "200 OK", br#"{"avatar":"abc"}"#.to_vec()),
            (GLOBAL_IMAGE, "200 OK", pixel(2)),
        ])
        .await;
        let (profile, _) = resolve(&cache, &base, bot(true, true)).await;
        let profile = profile.unwrap();
        assert_eq!(profile.icon_source, "global");
        assert_eq!(*profile.bytes.unwrap(), pixel(2));
        let paths: Vec<_> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.0.clone())
            .collect();
        assert_eq!(paths, [MEMBER, GUILD_IMAGE, GLOBAL_IMAGE]);
    }

    #[tokio::test]
    async fn rate_limit_pauses_member_lookups_for_a_bounded_time() {
        let (cache, base, requests) = serve_routes(vec![
            (MEMBER, "429 Too Many Requests", Vec::new()),
            (GLOBAL_IMAGE, "200 OK", pixel(2)),
        ])
        .await;
        for _ in 0..2 {
            let (profile, outcome) = resolve(&cache, &base, bot(true, true)).await;
            assert_eq!(outcome, "rate-limited");
            assert_eq!(profile.unwrap().icon_source, "global");
        }
        let member_requests = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.0 == MEMBER)
            .count();
        assert_eq!(member_requests, 1);
        let until = cache.retry_after.lock().unwrap().unwrap();
        assert!(until <= Instant::now() + MAX_RETRY_DELAY);
        assert!(until > Instant::now() + MAX_RETRY_DELAY - Duration::from_secs(30));
    }

    #[tokio::test]
    async fn rate_limited_entry_stays_cached_for_remaining_pause_without_refetching_image() {
        let (cache, base, requests) = serve_routes(vec![
            (MEMBER, "429 Too Many Requests", Vec::new()),
            (GLOBAL_IMAGE, "200 OK", pixel(2)),
        ])
        .await;
        let global = format!("{base}{GLOBAL_IMAGE}");
        let (mut receiver, hit) = cache
            .request_with_endpoints(&global, &global, Some(bot(true, true)))
            .unwrap();
        assert!(!hit);
        receiver
            .wait_for(|status| !matches!(status, Status::Pending))
            .await
            .unwrap();
        assert!(matches!(
            &*receiver.borrow(),
            Status::Ready(profile) if profile.icon_source == "global"
        ));

        let until = cache.retry_after.lock().unwrap().unwrap();
        let expires = cache
            .entries
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .expires;
        assert!(expires > Instant::now() + FAILURE_TTL);
        assert!(expires >= until - Duration::from_secs(1));
        assert!(expires <= until + Duration::from_secs(1));

        let (_second, second_hit) = cache
            .request_with_endpoints(&global, &global, Some(bot(true, true)))
            .unwrap();
        assert!(second_hit);
        let paths: Vec<_> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.0.clone())
            .collect();
        assert_eq!(paths, [MEMBER, GLOBAL_IMAGE]);
    }
}

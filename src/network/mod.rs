use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::body::Bytes;
use reqwest::{
    Client, Method, Response, StatusCode,
    header::{HeaderMap, HeaderValue, LOCATION},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::model::{ProxyMode, ProxySettings};

mod system_proxy;

#[derive(Debug)]
pub struct Interrupted(String);

impl Interrupted {
    pub fn with_message(message: impl Into<String>) -> anyhow::Error {
        Self(message.into()).into()
    }
}

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Interrupted {}

#[derive(Debug)]
pub struct NoSystemProxy;

impl std::fmt::Display for NoSystemProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("系统未配置代理")
    }
}

impl std::error::Error for NoSystemProxy {}

pub fn retryable_status(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

#[derive(Clone, Copy)]
pub enum Resource {
    Api,
    Artwork,
    Media,
    Release,
}

impl Resource {
    fn allows(self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let https = url.scheme() == "https";
        if !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        match self {
            Self::Api => {
                https && matches!(host.as_str(), "music.163.com" | "interface.music.163.com")
            }
            Self::Artwork | Self::Media => {
                (https || url.scheme() == "http")
                    && ["music.126.net", "music.163.com", "vod.126.net", "126.net"]
                        .iter()
                        .any(|domain| {
                            host == *domain
                                || host
                                    .strip_suffix(domain)
                                    .is_some_and(|prefix| prefix.ends_with('.'))
                        })
            }
            Self::Release => {
                https
                    && matches!(
                        host.as_str(),
                        "api.github.com"
                            | "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                            | "github-releases.githubusercontent.com"
                    )
            }
        }
    }
}

#[derive(Clone)]
pub struct Transport {
    inner: Arc<Mutex<Arc<Generation>>>,
    traffic: Arc<Traffic>,
    priority: Priority,
    on_demand_retry: Option<Arc<Generation>>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Priority {
    Playback,
    Interactive,
    Upcoming,
    Prefetch,
}

struct Traffic {
    startup: watch::Sender<usize>,
    artwork: Arc<Semaphore>,
    pages: Arc<Semaphore>,
}

pub struct MediaDemand(watch::Sender<usize>);

impl Drop for MediaDemand {
    fn drop(&mut self) {
        self.0.send_modify(|active| *active -= 1);
    }
}

struct Generation {
    route: Route,
    on_demand: bool,
    clients: Mutex<HashMap<Option<Url>, Client>>,
    preferred: Mutex<HashMap<String, Url>>,
    cancellation: CancellationToken,
}

enum Route {
    Direct,
    System,
    Custom(Url),
    Unavailable,
}

pub struct Reply {
    pub response: Response,
    pub cancellation: CancellationToken,
}

impl Reply {
    pub async fn bytes(mut self, limit: usize) -> Result<Bytes> {
        let read = async {
            let mut bytes = Vec::new();
            while let Some(chunk) = self.response.chunk().await.map_err(reqwest_error)? {
                ensure!(chunk.len() <= limit - bytes.len(), "响应超过大小限制");
                bytes.extend_from_slice(&chunk);
            }
            Ok(Bytes::from(bytes))
        };
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => Err(Interrupted::with_message("网络设置已更改")),
            result = tokio::time::timeout(Duration::from_secs(18), read) =>
                result.map_err(|_| Interrupted::with_message("等待网络响应超时"))?,
        }
    }
}

impl Transport {
    pub fn new(settings: &ProxySettings, password: Option<&str>) -> Self {
        let route = Route::from_settings(settings, password).unwrap_or(Route::Unavailable);
        Self {
            inner: Arc::new(Mutex::new(Arc::new(Generation::new(
                route,
                settings.on_demand,
            )))),
            traffic: Arc::new(Traffic {
                startup: watch::channel(0).0,
                artwork: Arc::new(Semaphore::new(2)),
                pages: Arc::new(Semaphore::new(1)),
            }),
            priority: Priority::Interactive,
            on_demand_retry: None,
        }
    }

    pub fn prioritized(&self, priority: Priority) -> Self {
        Self {
            priority,
            ..self.clone()
        }
    }

    pub fn for_on_demand_retry(&self) -> Option<Self> {
        let generation = self.inner.lock().unwrap().clone();
        (generation.on_demand && !matches!(generation.route, Route::Direct)).then(|| Self {
            on_demand_retry: Some(generation),
            ..self.clone()
        })
    }

    pub fn is_prefetch(&self) -> bool {
        self.priority == Priority::Prefetch
    }

    pub fn media_starting(&self) -> MediaDemand {
        self.traffic.startup.send_modify(|active| *active += 1);
        MediaDemand(self.traffic.startup.clone())
    }

    pub async fn prefetch(&self, resource: Resource) -> Result<OwnedSemaphorePermit> {
        let pool = match resource {
            Resource::Artwork => &self.traffic.artwork,
            _ => &self.traffic.pages,
        };
        let mut startup = self.traffic.startup.subscribe();
        loop {
            startup.wait_for(|&active| active == 0).await?;
            let permit = pool.clone().acquire_owned().await?;
            if *startup.borrow() == 0 {
                return Ok(permit);
            }
        }
    }

    pub fn replace(&self, settings: &ProxySettings, password: Option<&str>) -> Result<()> {
        let route = Route::from_settings(settings, password)?;
        let mut current = self.inner.lock().unwrap();
        current.cancellation.cancel();
        *current = Arc::new(Generation::new(route, settings.on_demand));
        Ok(())
    }

    pub fn validate_custom(settings: &ProxySettings, password: Option<&str>) -> Result<()> {
        Route::from_settings(settings, password)?;
        Ok(())
    }

    pub async fn get(&self, resource: Resource, url: Url, headers: HeaderMap) -> Result<Reply> {
        self.send(resource, url, Method::GET, headers, None).await
    }

    pub async fn post_form(
        &self,
        url: Url,
        headers: HeaderMap,
        form: Vec<(&str, String)>,
    ) -> Result<Reply> {
        self.send(Resource::Api, url, Method::POST, headers, Some(form))
            .await
    }

    async fn send(
        &self,
        resource: Resource,
        mut url: Url,
        method: Method,
        mut headers: HeaderMap,
        form: Option<Vec<(&str, String)>>,
    ) -> Result<Reply> {
        let require_proxy = self.on_demand_retry.is_some();
        let generation = self
            .on_demand_retry
            .clone()
            .unwrap_or_else(|| self.inner.lock().unwrap().clone());
        if !matches!(resource, Resource::Release) {
            let urgency = match self.priority {
                Priority::Playback => "u=0",
                Priority::Interactive => "u=2",
                Priority::Upcoming => "u=3",
                Priority::Prefetch => "u=6, i",
            };
            headers.insert("priority", HeaderValue::from_static(urgency));
        }
        let send = async {
            for _ in 0..=5 {
                ensure!(resource.allows(&url), "服务返回了无法使用的地址");
                let mut response = generation
                    .request(&url, &method, &headers, form.as_deref(), require_proxy)
                    .await;
                if method == Method::GET
                    && response
                        .as_ref()
                        .is_err_and(|error| error.is::<Interrupted>())
                {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    response = generation
                        .request(&url, &method, &headers, form.as_deref(), require_proxy)
                        .await;
                }
                let response = response?;
                if !response.status().is_redirection() {
                    return Ok(response);
                }
                ensure!(
                    !matches!(resource, Resource::Api),
                    "网易云接口重定向，暂时无法访问"
                );
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .context("重定向地址缺失")?;
                url = url.join(location).context("重定向地址无效")?;
            }
            bail!("重定向次数过多");
        };
        tokio::select! {
            biased;
            _ = generation.cancellation.cancelled() => Err(Interrupted::with_message("网络设置已更改")),
            result = tokio::time::timeout(Duration::from_secs(35), send) => Ok(Reply {
                response: result.map_err(|_| Interrupted::with_message("连接服务超时"))??,
                cancellation: generation.cancellation.clone(),
            }),
        }
    }
}

impl Generation {
    fn new(route: Route, on_demand: bool) -> Self {
        Self {
            route,
            on_demand,
            clients: Mutex::new(HashMap::new()),
            preferred: Mutex::new(HashMap::new()),
            cancellation: CancellationToken::new(),
        }
    }

    async fn proxies(&self, target: &Url, require_proxy: bool) -> Result<Vec<Option<Url>>> {
        if self.on_demand && !require_proxy {
            return Ok(vec![None]);
        }
        match &self.route {
            Route::Direct => Ok(vec![None]),
            Route::Custom(url) => Ok(vec![Some(url.clone())]),
            Route::Unavailable => bail!("代理配置无效，请在设置中重新保存"),
            Route::System => {
                let target = target.clone();
                let proxies =
                    tokio::task::spawn_blocking(move || system_proxy::resolve(&target)).await??;
                if proxies.is_empty() {
                    if require_proxy {
                        return Err(NoSystemProxy.into());
                    }
                    Ok(vec![None])
                } else {
                    Ok(proxies.into_iter().map(Some).collect())
                }
            }
        }
    }

    async fn request(
        &self,
        target: &Url,
        method: &Method,
        headers: &HeaderMap,
        form: Option<&[(&str, String)]>,
        require_proxy: bool,
    ) -> Result<Response> {
        let mut candidates = self.proxies(target, require_proxy).await?;
        let origin = target.origin().ascii_serialization();
        if let Some(preferred) = self.preferred.lock().unwrap().get(&origin)
            && let Some(position) = candidates
                .iter()
                .position(|route| route.as_ref() == Some(preferred))
        {
            candidates.swap(0, position);
        }
        let mut candidates = candidates.into_iter().peekable();
        while let Some(proxy) = candidates.next() {
            let client = self.client(proxy.clone())?;
            let mut request = client
                .request(method.clone(), target.clone())
                .headers(headers.clone());
            if let Some(form) = form {
                request = request.form(form);
            }
            match request.send().await {
                Ok(response)
                    if response.status() == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED =>
                {
                    if candidates.peek().is_none() {
                        bail!("代理认证失败，请检查代理用户名和密码");
                    }
                }
                Ok(response) => {
                    if let Some(proxy) = proxy {
                        let mut preferred = self.preferred.lock().unwrap();
                        if preferred.len() >= 64 {
                            preferred.clear();
                        }
                        preferred.insert(origin, proxy);
                    }
                    return Ok(response);
                }
                Err(error) => {
                    let connection =
                        error.is_connect() || method == Method::GET && error.is_timeout();
                    if !connection || candidates.peek().is_none() {
                        if proxy.is_some() && connection {
                            return Err(Interrupted::with_message("代理连接失败，请检查代理设置"));
                        }
                        return Err(reqwest_error(error));
                    }
                }
            }
        }
        bail!("没有可用的网络路由")
    }

    fn client(&self, proxy: Option<Url>) -> Result<Client> {
        let mut clients = self.clients.lock().unwrap();
        if let Some(client) = clients.get(&proxy) {
            return Ok(client.clone());
        }
        let mut builder = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(12))
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(2)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("Longa/", env!("CARGO_PKG_VERSION")));
        if let Some(url) = &proxy {
            builder = builder.proxy(reqwest::Proxy::all(url.as_str()).context("代理地址无效")?);
        }
        let client = builder.build().context("无法初始化网络连接")?;
        if clients.len() >= 16 {
            clients.clear();
        }
        clients.insert(proxy, client.clone());
        Ok(client)
    }
}

impl Route {
    fn from_settings(settings: &ProxySettings, password: Option<&str>) -> Result<Self> {
        match settings.mode {
            ProxyMode::Off => Ok(Self::Direct),
            ProxyMode::System => Ok(Self::System),
            ProxyMode::Custom => {
                let mut url = Url::parse(settings.address.trim())
                    .map_err(|_| anyhow!("请输入完整的代理地址，例如 http://127.0.0.1:7890"))?;
                ensure!(
                    matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
                        && url.host().is_some()
                        && url.port_or_known_default().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && matches!(url.path(), "" | "/")
                        && url.query().is_none()
                        && url.fragment().is_none(),
                    "代理地址格式无效，请将用户名和密码填在独立字段中"
                );
                if url.scheme() == "socks5" {
                    url = Url::parse(&url.as_str().replacen("socks5:", "socks5h:", 1))?;
                }
                if !settings.username.is_empty() {
                    url.set_username(&settings.username)
                        .map_err(|_| anyhow!("代理用户名无效"))?;
                    url.set_password(password)
                        .map_err(|_| anyhow!("代理密码无效"))?;
                }
                Ok(Self::Custom(url))
            }
        }
    }
}

fn reqwest_error(error: reqwest::Error) -> anyhow::Error {
    let interrupted = error.is_connect()
        || error.is_timeout()
        || error.is_body()
        || (!error.is_builder() && error.is_request());
    let error = error.without_url();
    if interrupted {
        Interrupted::with_message("网络连接中断")
    } else {
        anyhow!("网络请求失败：{error}")
    }
}

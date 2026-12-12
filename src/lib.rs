//! Entry points, request guards and the WebSocket upgrade. No protocol logic lives here.
//!
//! The local module is named `worker`, like the `worker` crate, so the crate is always
//! referred to as `::worker` (PORTING.md §2).

mod worker;

use ::worker::{
    durable_object, event, Context, DurableObject, Env, Fetcher, Request, RequestInit, Response,
    Result, State, WebSocketPair,
};

const DO_BINDING: &str = "WISP_DO";
const DEFAULT_REGION: &str = "wnam";
const LOCATIONS: &[&str] = &[
    "wnam", "enam", "sam", "weur", "eeur", "apac", "oc", "afr", "me",
];

const NGINX_WELCOME: &str = r#"<!DOCTYPE html>
<html>
<head>
<title>Welcome to nginx!</title>
<style>
    body {
        width: 35em;
        margin: 0 auto;
        font-family: Tahoma, Verdana, Arial, sans-serif;
    }
</style>
</head>
<body>
<h1>Welcome to nginx!</h1>
<p>If you see this page, the nginx web server is successfully installed and
working. Further configuration is required.</p>

<p>For online documentation and support please refer to
<a href="http://nginx.org/">nginx.org</a>.<br/>
Commercial support is available at
<a href="http://nginx.com/">nginx.com</a>.</p>

<p><em>Thank you for using nginx.</em></p>
</body>
</html>"#;

const NGINX_404: &str = r#"<!DOCTYPE html>
<html>
<head><title>404 Not Found</title></head>
<body>
<center><h1>404 Not Found</h1></center>
<hr><center>nginx</center>
</body>
</html>"#;

#[derive(Debug, PartialEq, Eq)]
enum HttpRoute {
    Asset(String),
    NginxWelcome,
    RedirectToPrefix,
    NginxNotFound,
}

#[event(start)]
fn start() {
    console_error_panic_hook::set_once();
}

/// Short plain-text response; never leaks internals.
fn plain(status: u16, msg: &str, upgrade: bool) -> Result<Response> {
    let mut resp = Response::ok(msg)?.with_status(status);
    let h = resp.headers_mut();
    h.set("content-type", "text/plain; charset=utf-8")?;
    if upgrade {
        h.set("upgrade", "websocket")?;
        h.set("connection", "Upgrade")?;
    }
    Ok(resp)
}

fn nginx_html(status: u16, body: &str) -> Result<Response> {
    let mut resp = Response::ok(body)?.with_status(status);
    let headers = resp.headers_mut();
    headers.set("content-type", "text/html; charset=UTF-8")?;
    headers.set("cache-control", "no-store")?;
    headers.set("server", "nginx")?;
    Ok(resp)
}

fn route_http_path(prefix: &str, path: &str) -> HttpRoute {
    if prefix == "/" {
        return HttpRoute::Asset(path.to_string());
    }
    if path == "/" {
        return HttpRoute::NginxWelcome;
    }
    if path == prefix.trim_end_matches('/') {
        return HttpRoute::RedirectToPrefix;
    }
    if let Some(rest) = path.strip_prefix(prefix) {
        let asset_path = if rest.is_empty() {
            "/".to_string()
        } else {
            format!("/{rest}")
        };
        return HttpRoute::Asset(asset_path);
    }
    HttpRoute::NginxNotFound
}

fn rewrite_asset_request(req: Request, path: String) -> Result<Request> {
    let mut url = req.url()?;
    url.set_path(&path);
    let body = req.inner().body().map(Into::into);
    let mut init = RequestInit::new();
    init.with_method(req.method())
        .with_headers(req.headers().clone())
        .with_body(body);
    Request::new_with_init(url.as_str(), &init)
}

fn config(env: &Env) -> worker::Config {
    worker::Config::from_vars(|name| {
        env.var(name)
            .or_else(|_| env.secret(name))
            .ok()
            .map(|v| v.to_string())
    })
}

fn env_string(env: &Env, name: &str) -> Option<String> {
    env.var(name)
        .or_else(|_| env.secret(name))
        .ok()
        .map(|v| v.to_string())
}

fn do_region(env: &Env) -> String {
    env_string(env, "REGION")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| LOCATIONS.contains(&value.as_str()))
        .unwrap_or_else(|| DEFAULT_REGION.to_string())
}

fn do_shards(env: &Env) -> u32 {
    env_string(env, "DO_SHARDS")
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(2)
        .clamp(1, 64)
}

fn instance_name(region: &str, shard: u32, shards: u32) -> String {
    let base = format!("wisp-{region}");
    if shards <= 1 {
        base
    } else {
        format!("{base}-{shard}")
    }
}

fn validate_request(req: &Request, cfg: &worker::Config) -> Result<Option<Response>> {
    let url = req.url()?;
    // wss:// only. Cloudflare terminates TLS; plain http is never upgraded.
    if url.scheme() != "https" {
        return Ok(Some(plain(426, "Use wss:// (https) to connect.\n", false)?));
    }
    // Wisp URL rule: the path ends with "/" (wsproxy-style /prefix/host:port paths are not served).
    let path = url.path();
    if !path.starts_with(cfg.path_prefix.as_str()) || !path.ends_with('/') {
        return Ok(Some(nginx_html(404, NGINX_404)?));
    }
    let wants_ws = req
        .headers()
        .get("upgrade")?
        .map(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("websocket")))
        .unwrap_or(false);
    if !wants_ws {
        return Ok(Some(plain(
            426,
            "Wisp endpoint: WebSocket upgrade required.\n",
            true,
        )?));
    }
    Ok(None)
}

fn wants_websocket(req: &Request) -> Result<bool> {
    Ok(req
        .headers()
        .get("upgrade")?
        .map(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("websocket")))
        .unwrap_or(false))
}

fn serve_websocket(cfg: worker::Config) -> Result<Response> {
    // No Sec-WebSocket-Protocol is echoed, even if the client offers subprotocols.
    let pair = WebSocketPair::new()?;
    // Compatibility dates >= 2026-03-17 (`websocket_standard_binary_type`) default binaryType to
    // "blob"; Wisp packets must arrive as ArrayBuffers. Set it before accept(), as documented.
    pair.server
        .as_ref()
        .set_binary_type(::worker::web_sys::BinaryType::Arraybuffer);
    pair.server.accept()?;
    wasm_bindgen_futures::spawn_local(worker::run_session(pair.server, cfg));
    Response::from_websocket(pair.client)
}

/// Durable Object entry point. A named instance owns the long-lived WISP sessions
/// and all of their connection-pool, stream and flow-control state.
#[durable_object(fetch)]
pub struct WispDo {
    _state: State,
    env: Env,
}

impl DurableObject for WispDo {
    fn new(state: State, env: Env) -> Self {
        Self {
            _state: state,
            env,
        }
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        let cfg = config(&self.env);
        if let Some(response) = validate_request(&req, &cfg)? {
            return Ok(response);
        }
        serve_websocket(cfg)
    }
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    // With the default prefix, serve the application exactly as before. A hidden
    // prefix turns the public root into an nginx welcome page, rejects every
    // outside path as nginx 404, and serves the app beneath the prefix after
    // stripping it from the assets request.
    if !wants_websocket(&req)? {
        let cfg = config(&env);
        if cfg.path_prefix != "/" {
            let url = req.url()?;
            match route_http_path(&cfg.path_prefix, url.path()) {
                HttpRoute::NginxWelcome => return nginx_html(200, NGINX_WELCOME),
                HttpRoute::NginxNotFound => return nginx_html(404, NGINX_404),
                HttpRoute::RedirectToPrefix => {
                    let mut target = url;
                    target.set_path(&cfg.path_prefix);
                    return Response::redirect_with_status(target, 302);
                }
                HttpRoute::Asset(path) => {
                    let assets = env.get_binding::<Fetcher>("ASSETS")?;
                    return assets
                        .fetch_request(rewrite_asset_request(req, path)?)
                        .await;
                }
            }
        }
        // The assets binding owns MIME types, ETags, ranges and the `_headers` rules.
        let assets = env.get_binding::<Fetcher>("ASSETS")?;
        return assets.fetch_request(req).await;
    }

    let cfg = config(&env);
    if let Some(response) = validate_request(&req, &cfg)? {
        return Ok(response);
    }

    let region = do_region(&env);
    let shards = do_shards(&env);
    let shard = if shards > 1 {
        (::worker::js_sys::Math::random() * shards as f64).floor() as u32
    } else {
        0
    };
    let name = instance_name(&region, shard, shards);
    let namespace = env.durable_object(DO_BINDING)?;
    let stub = namespace.get_by_name_with_location_hint(&name, &region)?;
    stub.fetch_with_request(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_single_and_sharded_instances() {
        assert_eq!(instance_name("wnam", 0, 1), "wisp-wnam");
        assert_eq!(instance_name("apac", 3, 4), "wisp-apac-3");
    }

    #[test]
    fn default_prefix_serves_all_assets_unchanged() {
        assert_eq!(
            route_http_path("/", "/"),
            HttpRoute::Asset("/".to_string())
        );
        assert_eq!(
            route_http_path("/", "/assets/index.js"),
            HttpRoute::Asset("/assets/index.js".to_string())
        );
    }

    #[test]
    fn hidden_prefix_disguises_public_paths() {
        assert_eq!(route_http_path("/secret/", "/"), HttpRoute::NginxWelcome);
        assert_eq!(
            route_http_path("/secret/", "/assets/index.js"),
            HttpRoute::NginxNotFound
        );
        assert_eq!(
            route_http_path("/secret/", "/secret"),
            HttpRoute::RedirectToPrefix
        );
    }

    #[test]
    fn hidden_prefix_serves_application_beneath_prefix() {
        assert_eq!(
            route_http_path("/secret/", "/secret/"),
            HttpRoute::Asset("/".to_string())
        );
        assert_eq!(
            route_http_path("/secret/", "/secret/assets/index.js"),
            HttpRoute::Asset("/assets/index.js".to_string())
        );
        assert_eq!(
            route_http_path("/secret/", "/secret/wisp/"),
            HttpRoute::Asset("/wisp/".to_string())
        );
    }
}

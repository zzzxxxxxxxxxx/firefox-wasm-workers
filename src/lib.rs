//! Entry points, request guards and the WebSocket upgrade. No protocol logic lives here.
//!
//! The local module is named `worker`, like the `worker` crate, so the crate is always
//! referred to as `::worker` (PORTING.md §2).

mod worker;

use ::worker::{
    durable_object, event, Context, DurableObject, Env, Fetcher, Request, Response, Result, State,
    WebSocketPair,
};

const DO_BINDING: &str = "WISP_DO";
const DEFAULT_REGION: &str = "wnam";
const LOCATIONS: &[&str] = &[
    "wnam", "enam", "sam", "weur", "eeur", "apac", "oc", "afr", "me",
];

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
        return Ok(Some(plain(404, "Not Found\n", false)?));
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
    // Non-WebSocket traffic is the Firefox-WASM application and its assets.
    // The assets binding owns MIME types, ETags, ranges and the `_headers` rules.
    if !wants_websocket(&req)? {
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
}

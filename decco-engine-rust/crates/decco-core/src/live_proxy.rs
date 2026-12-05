use axum::{
    body::Body,
    extract::Query,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use tracing::{error, warn};
use url::Url;

const MAX_LIVE_PROXY_REDIRECTS: usize = 8;

/// Dedicated HTTP client with automatic redirects DISABLED so every redirect hop
/// is individually validated against SSRF rules before connecting.
static NO_REDIRECT_CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 0.0.0.0/8 (unspecified / current network)
    if o[0] == 0 {
        return false;
    }
    // 10.0.0.0/8 (RFC1918 private)
    if o[0] == 10 {
        return false;
    }
    // 100.64.0.0/10 (RFC6598 CGNAT / shared address space)
    if o[0] == 100 && (64..=127).contains(&o[1]) {
        return false;
    }
    // 127.0.0.0/8 (loopback)
    if o[0] == 127 {
        return false;
    }
    // 169.254.0.0/16 (link-local & cloud metadata 169.254.169.254)
    if o[0] == 169 && o[1] == 254 {
        return false;
    }
    // 172.16.0.0/12 (RFC1918 private)
    if o[0] == 172 && (16..=31).contains(&o[1]) {
        return false;
    }
    // 192.0.0.0/24 (IETF protocol assignments) & 192.0.2.0/24 (TEST-NET-1)
    if o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2) {
        return false;
    }
    // 192.168.0.0/16 (RFC1918 private)
    if o[0] == 192 && o[1] == 168 {
        return false;
    }
    // 198.18.0.0/15 (benchmarking)
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    // 198.51.100.0/24 (TEST-NET-2) & 203.0.113.0/24 (TEST-NET-3)
    if (o[0] == 198 && o[1] == 51 && o[2] == 100) || (o[0] == 203 && o[1] == 0 && o[2] == 113) {
        return false;
    }
    // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved / broadcast 255.255.255.255)
    if o[0] >= 224 {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    // Handle IPv4-mapped IPv6 addresses (e.g. ::ffff:127.0.0.1, ::ffff:169.254.169.254)
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let segs = ip.segments();
    // fc00::/7 (Unique Local Address / private)
    if (segs[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // fe80::/10 (link-local)
    if (segs[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // fec0::/10 (deprecated site-local)
    if (segs[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // 2001:db8::/32 (documentation)
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return false;
    }
    true
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_blocked_hostname(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".home.arpa")
        || lower == "metadata.google.internal"
        || lower == "metadata"
}

/// Validates that a URL is HTTP/HTTPS, has no embedded credentials, does not target
/// internal hostnames, and resolves exclusively to public routable IP addresses.
pub async fn validate_live_proxy_url(parsed: &Url) -> Result<(), &'static str> {
    if !is_allowed_live_proxy_protocol(parsed.scheme()) {
        return Err("Unsupported protocol");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URLs with embedded credentials are not allowed");
    }

    let host_str = parsed.host_str().ok_or("Missing host")?;
    let host_clean = host_str.trim_start_matches('[').trim_end_matches(']');

    if is_blocked_hostname(host_clean) {
        return Err("Access to internal or local hostnames is forbidden");
    }

    // If host is a literal IP address, validate it directly without DNS
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err("Access to private, loopback, or reserved IP addresses is forbidden");
        }
        return Ok(());
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let resolved = tokio::net::lookup_host((host_clean, port))
        .await
        .map_err(|_| "Failed to resolve target host")?;

    let mut found_any = false;
    for addr in resolved {
        found_any = true;
        if !is_public_ip(addr.ip()) {
            return Err("Target host resolves to a private or reserved IP address");
        }
    }

    if !found_any {
        return Err("Target host resolved to no addresses");
    }

    Ok(())
}

fn sanitize_local_host_header(raw_host: Option<&str>, primary_port: u16) -> String {
    if let Some(h) = raw_host {
        let trimmed = h.trim();
        if let Ok(u) = Url::parse(&format!("http://{}", trimmed)) {
            if matches!(u.host_str(), Some("127.0.0.1") | Some("localhost")) {
                return trimmed.to_string();
            }
        }
    }
    format!("127.0.0.1:{}", primary_port)
}

#[derive(Debug, Deserialize)]
pub struct LiveProxyQuery {
    pub url: Option<String>,
    #[serde(rename = "ref")]
    pub referrer: Option<String>,
    pub ua: Option<String>,
    pub probe: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ForwardOpts {
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveProbeResponse {
    pub content_type: String,
    pub final_url: String,
    pub status: u16,
    pub first_bytes: String,
    pub sample_text: String,
}

fn is_allowed_live_proxy_protocol(scheme: &str) -> bool {
    scheme == "http" || scheme == "https"
}

fn build_engine_live_proxy_url(target: &str, host: &str, opts: &ForwardOpts) -> String {
    let base = format!("http://{}/live/proxy", host);
    if let Ok(mut proxied) = Url::parse(&base) {
        {
            let mut pairs = proxied.query_pairs_mut();
            pairs.append_pair("url", target);
            if let Some(ref r) = opts.referrer {
                if !r.is_empty() {
                    pairs.append_pair("ref", r);
                }
            }
            if let Some(ref ua) = opts.user_agent {
                if !ua.is_empty() {
                    pairs.append_pair("ua", ua);
                }
            }
        }
        proxied.to_string()
    } else {
        target.to_string()
    }
}

fn absolutize_live_proxy_line(line: &str, base_url: &str) -> String {
    if let Ok(base) = Url::parse(base_url) {
        if let Ok(joined) = base.join(line) {
            return joined.to_string();
        }
    }
    line.to_string()
}

pub fn rewrite_live_manifest(manifest: &str, base_url: &str, host: &str, opts: &ForwardOpts) -> String {
    let uri_re = Regex::new(r#"URI="([^"]+)""#).unwrap();
    manifest
        .split('\n')
        .map(|raw_line| {
            let line = raw_line.trim();
            if line.is_empty() {
                return raw_line.to_string();
            }
            if line.starts_with('#') {
                if raw_line.contains("URI=\"") {
                    return uri_re
                        .replace_all(raw_line, |caps: &regex::Captures| {
                            let uri = &caps[1];
                            if uri.is_empty() || uri.starts_with("data:") || uri.starts_with("blob:")
                            {
                                format!("URI=\"{}\"", uri)
                            } else {
                                let absolute = absolutize_live_proxy_line(uri, base_url);
                                format!(
                                    "URI=\"{}\"",
                                    build_engine_live_proxy_url(&absolute, host, opts)
                                )
                            }
                        })
                        .to_string();
                }
                return raw_line.to_string();
            }

            let absolute = absolutize_live_proxy_line(line, base_url);
            build_engine_live_proxy_url(&absolute, host, opts)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn rewrite_live_dash_manifest(
    manifest: &str,
    base_url: &str,
    host: &str,
    opts: &ForwardOpts,
) -> String {
    let base_url_re = Regex::new(r"<(BaseURL)>([^<]+)</BaseURL>").unwrap();
    let attr_re = Regex::new(r#"(media|initialization|sourceURL|href)="([^"]+)""#).unwrap();

    let step1 = base_url_re.replace_all(manifest, |caps: &regex::Captures| {
        let tag = &caps[1];
        let val = &caps[2];
        if val.is_empty() || val.starts_with("data:") || val.starts_with("blob:") {
            caps[0].to_string()
        } else {
            let absolute = absolutize_live_proxy_line(val, base_url);
            format!(
                "<{tag}>{}</{tag}>",
                build_engine_live_proxy_url(&absolute, host, opts)
            )
        }
    });

    attr_re
        .replace_all(&step1, |caps: &regex::Captures| {
            let attr = &caps[1];
            let val = &caps[2];
            if val.is_empty() || val.starts_with("data:") || val.starts_with("blob:") {
                caps[0].to_string()
            } else {
                let absolute = absolutize_live_proxy_line(val, base_url);
                format!(
                    "{attr}=\"{}\"",
                    build_engine_live_proxy_url(&absolute, host, opts)
                )
            }
        })
        .to_string()
}

async fn send_with_safe_redirects(
    initial_url: &Url,
    ua: &str,
    accept: &str,
    ref_override: Option<&str>,
    range_header: Option<&str>,
) -> Result<reqwest::Response, (StatusCode, String)> {
    let mut current_url = initial_url.clone();

    for hop in 0..=MAX_LIVE_PROXY_REDIRECTS {
        if let Err(reason) = validate_live_proxy_url(&current_url).await {
            warn!(
                "[Live Proxy SSRF Guard] Blocked target {} (hop {}): {}",
                current_url, hop, reason
            );
            return Err((StatusCode::FORBIDDEN, reason.to_string()));
        }

        let mut req = NO_REDIRECT_CLIENT
            .request(reqwest::Method::GET, current_url.as_str())
            .header("User-Agent", ua)
            .header("Accept", accept);

        if let Some(r) = ref_override {
            req = req.header("Referer", r);
            if let Ok(ref_url) = Url::parse(r) {
                let origin = ref_url.origin().ascii_serialization();
                if origin != "null" {
                    req = req.header("Origin", origin);
                }
            }
        }

        if let Some(rng) = range_header {
            req = req.header("Range", rng);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;

        if resp.status().is_redirection() {
            if hop == MAX_LIVE_PROXY_REDIRECTS {
                return Err((StatusCode::BAD_GATEWAY, "Too many redirects".to_string()));
            }
            let loc = match resp.headers().get("location").and_then(|v| v.to_str().ok()) {
                Some(l) if !l.trim().is_empty() => l.trim(),
                _ => return Ok(resp),
            };
            let next_url = current_url
                .join(loc)
                .map_err(|_| (StatusCode::BAD_GATEWAY, "Invalid redirect Location".to_string()))?;
            current_url = next_url;
            continue;
        }

        return Ok(resp);
    }

    Err((StatusCode::BAD_GATEWAY, "Too many redirects".to_string()))
}

pub async fn handle_live_proxy(
    Query(query): Query<LiveProxyQuery>,
    headers: HeaderMap,
    primary_port: u16,
    _client: &reqwest::Client,
) -> Response {
    let target = match query.url {
        Some(ref u) if !u.trim().is_empty() => u.trim().to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Missing url parameter" })),
            )
                .into_response()
        }
    };

    let parsed = match Url::parse(&target) {
        Ok(u) => u,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid url parameter" })),
            )
                .into_response()
        }
    };

    if let Err(reason) = validate_live_proxy_url(&parsed).await {
        warn!("[Live Proxy SSRF Guard] Rejected URL {}: {}", parsed, reason);
        let status = if reason == "Unsupported protocol" {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::FORBIDDEN
        };
        return (status, Json(json!({ "error": reason }))).into_response();
    }

    let should_probe = query.probe.as_deref() == Some("1");
    let host = sanitize_local_host_header(
        headers.get("host").and_then(|h| h.to_str().ok()),
        primary_port,
    );

    let mut forward_opts = ForwardOpts {
        referrer: query.referrer.clone().filter(|s| !s.is_empty()),
        user_agent: query.ua.clone().filter(|s| !s.is_empty()),
    };

    let ua = forward_opts
        .user_agent
        .clone()
        .or_else(|| {
            headers
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string()
        });

    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("*/*")
        .to_string();

    let range_header = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let effective_initial_range = if should_probe {
        Some("bytes=0-511")
    } else {
        range_header.as_deref()
    };

    let mut upstream = match send_with_safe_redirects(
        &parsed,
        &ua,
        &accept,
        forward_opts.referrer.as_deref(),
        effective_initial_range,
    )
    .await
    {
        Ok(r) => r,
        Err((status, details)) => {
            if status == StatusCode::FORBIDDEN {
                return (status, Json(json!({ "error": details }))).into_response();
            }
            error!("[Live Proxy] Failed: {}", details);
            return (
                status,
                Json(json!({ "error": "Failed to proxy live stream", "details": details })),
            )
                .into_response();
        }
    };

    // Retry with spoofed Referer/Origin on 401/403
    if (upstream.status() == reqwest::StatusCode::FORBIDDEN
        || upstream.status() == reqwest::StatusCode::UNAUTHORIZED)
        && forward_opts.referrer.is_none()
    {
        let origin_str = parsed.origin().ascii_serialization();
        let spoof_ref = format!("{}/", origin_str);
        if let Ok(retry_res) = send_with_safe_redirects(
            &parsed,
            &ua,
            &accept,
            Some(&spoof_ref),
            effective_initial_range,
        )
        .await
        {
            if retry_res.status().is_success() {
                forward_opts.referrer = Some(spoof_ref);
            }
            upstream = retry_res;
        }
    }

    // Probe fallback: if server rejects Range (416) or returns 405, retry plain GET without Range
    if should_probe
        && (upstream.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
            || upstream.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED)
    {
        if let Ok(retry_res) = send_with_safe_redirects(
            &parsed,
            &ua,
            &accept,
            forward_opts.referrer.as_deref(),
            None,
        )
        .await
        {
            upstream = retry_res;
        }
    }

    if !upstream.status().is_success() {
        let code =
            StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return (
            code,
            Json(json!({ "error": format!("Upstream request failed with {}", upstream.status().as_u16()) })),
        )
            .into_response();
    }

    let content_type = upstream
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let effective_base_url = upstream.url().to_string();
    let effective_pathname = upstream.url().path().to_ascii_lowercase();

    if should_probe {
        let status_u16 = upstream.status().as_u16();
        let bytes = upstream.bytes().await.unwrap_or_default();
        let slice = &bytes[..bytes.len().min(512)];
        let sample_text = String::from_utf8_lossy(slice).to_string();
        let first_bytes = slice[..slice.len().min(16)]
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();

        return (
            StatusCode::OK,
            [("Cache-Control", "no-store")],
            Json(LiveProbeResponse {
                content_type,
                final_url: effective_base_url,
                status: status_u16,
                first_bytes,
                sample_text,
            }),
        )
            .into_response();
    }

    let is_known_hls = effective_pathname.ends_with(".m3u8")
        || effective_pathname.ends_with(".m3u")
        || content_type.to_ascii_lowercase().contains("mpegurl");
    let is_known_dash = effective_pathname.ends_with(".mpd")
        || content_type
            .to_ascii_lowercase()
            .contains("application/dash+xml");

    if is_known_hls {
        let manifest = upstream.text().await.unwrap_or_default();
        let rewritten =
            rewrite_live_manifest(&manifest, &effective_base_url, &host, &forward_opts);
        return (
            StatusCode::OK,
            [
                ("Content-Type", "application/vnd.apple.mpegurl"),
                ("Cache-Control", "no-store"),
            ],
            rewritten,
        )
            .into_response();
    }

    if is_known_dash {
        let manifest = upstream.text().await.unwrap_or_default();
        let rewritten =
            rewrite_live_dash_manifest(&manifest, &effective_base_url, &host, &forward_opts);
        return (
            StatusCode::OK,
            [
                ("Content-Type", "application/dash+xml"),
                ("Cache-Control", "no-store"),
            ],
            rewritten,
        )
            .into_response();
    }

    let content_length = upstream
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);

    let might_be_text_manifest = content_type.starts_with("text/")
        || content_type.contains("xml")
        || (content_length > 0
            && content_length < 256 * 1024
            && !effective_pathname.ends_with(".ts")
            && !effective_pathname.ends_with(".m4s"));

    if might_be_text_manifest {
        let upstream_status =
            StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
        return match upstream.bytes().await {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let trimmed = text.trim_start();
                if trimmed.starts_with("#EXTM3U") {
                    let rewritten =
                        rewrite_live_manifest(&text, &effective_base_url, &host, &forward_opts);
                    return (
                        StatusCode::OK,
                        [
                            ("Content-Type", "application/vnd.apple.mpegurl"),
                            ("Cache-Control", "no-store"),
                        ],
                        rewritten,
                    )
                        .into_response();
                }
                if (trimmed.starts_with("<?xml") && trimmed.contains("<MPD"))
                    || trimmed.starts_with("<MPD")
                {
                    let rewritten = rewrite_live_dash_manifest(
                        &text,
                        &effective_base_url,
                        &host,
                        &forward_opts,
                    );
                    return (
                        StatusCode::OK,
                        [
                            ("Content-Type", "application/dash+xml"),
                            ("Cache-Control", "no-store"),
                        ],
                        rewritten,
                    )
                        .into_response();
                }

                let mut resp = Response::new(Body::from(bytes));
                *resp.status_mut() = upstream_status;
                if !content_type.is_empty() {
                    if let Ok(val) = content_type.parse() {
                        resp.headers_mut().insert("Content-Type", val);
                    }
                }
                resp.headers_mut()
                    .insert("Cache-Control", "no-store".parse().unwrap());
                resp
            }
            Err(_) => (StatusCode::BAD_GATEWAY, "Failed to read upstream body").into_response(),
        };
    }

    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut response_builder = Response::builder()
        .status(status)
        .header("Cache-Control", "no-store");

    if !content_type.is_empty() {
        response_builder = response_builder.header("Content-Type", content_type);
    }

    for (key, value) in upstream.headers().iter() {
        let lower = key.as_str().to_ascii_lowercase();
        if lower == "content-type"
            || lower == "content-length"
            || lower == "content-encoding"
            || lower == "transfer-encoding"
        {
            continue;
        }
        response_builder = response_builder.header(key, value);
    }

    let stream = upstream.bytes_stream();
    let body = Body::from_stream(stream);
    response_builder.body(body).unwrap_or_else(|_| {
        (StatusCode::BAD_GATEWAY, "Failed to stream upstream body").into_response()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_live_manifest_absolutizes_and_proxies_segments_and_keys() {
        let m3u8 = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/k.key\"\n#EXTINF:6.0,\nseg0.ts\n";
        let opts = ForwardOpts {
            referrer: Some("https://player.example/".to_string()),
            user_agent: None,
        };
        let out = rewrite_live_manifest(m3u8, "https://cdn.example/live/index.m3u8", "127.0.0.1:18889", &opts);
        assert!(out.contains("http://127.0.0.1:18889/live/proxy?url=https%3A%2F%2Fcdn.example%2Flive%2Fkeys%2Fk.key"));
        assert!(out.contains("http://127.0.0.1:18889/live/proxy?url=https%3A%2F%2Fcdn.example%2Flive%2Fseg0.ts"));
        assert!(out.contains("ref=https%3A%2F%2Fplayer.example%2F"));
    }

    #[test]
    fn rewrite_live_dash_manifest_proxies_base_url_and_attributes() {
        let mpd = "<MPD><BaseURL>media/</BaseURL><SegmentTemplate initialization=\"init.mp4\" media=\"seg-$Number$.m4s\"/></MPD>";
        let opts = ForwardOpts { referrer: None, user_agent: None };
        let out = rewrite_live_dash_manifest(mpd, "https://cdn.example/dash/manifest.mpd", "127.0.0.1:18889", &opts);
        assert!(out.contains("<BaseURL>http://127.0.0.1:18889/live/proxy?url=https%3A%2F%2Fcdn.example%2Fdash%2Fmedia%2F</BaseURL>"));
        assert!(out.contains("initialization=\"http://127.0.0.1:18889/live/proxy?url=https%3A%2F%2Fcdn.example%2Fdash%2Finit.mp4\""));
    }

    #[test]
    fn ssrf_guard_blocks_private_loopback_metadata_and_allows_public_ips() {
        let blocked = [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "127.1.2.3",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:192.168.0.10",
        ];
        for raw in blocked {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_public_ip(ip), "expected {} to be blocked", raw);
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",
            "2606:4700:4700::1111",
        ];
        for raw in allowed {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_public_ip(ip), "expected {} to be allowed", raw);
        }
    }

    #[tokio::test]
    async fn validate_live_proxy_url_rejects_local_and_private_targets() {
        let bad_urls = [
            "http://127.0.0.1:8888/download/list",
            "http://localhost:8888/ping",
            "http://[::1]:8888/ping",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.168.1.1/admin",
            "http://10.0.0.5:8080/",
            "http://router.local/status",
            "http://metadata.google.internal/",
            "http://user:pass@1.1.1.1/stream.m3u8",
            "file:///etc/passwd",
        ];
        for raw in bad_urls {
            let url = Url::parse(raw).unwrap();
            assert!(
                validate_live_proxy_url(&url).await.is_err(),
                "expected {} to be rejected",
                raw
            );
        }

        let ok_url = Url::parse("https://1.1.1.1/live.m3u8").unwrap();
        assert!(validate_live_proxy_url(&ok_url).await.is_ok());
    }

    #[test]
    fn sanitize_local_host_header_prevents_host_injection() {
        assert_eq!(sanitize_local_host_header(Some("127.0.0.1:18889"), 8888), "127.0.0.1:18889");
        assert_eq!(sanitize_local_host_header(Some("localhost:8888"), 8888), "localhost:8888");
        assert_eq!(sanitize_local_host_header(Some("evil.com:8888"), 8888), "127.0.0.1:8888");
        assert_eq!(sanitize_local_host_header(None, 8888), "127.0.0.1:8888");
    }
}


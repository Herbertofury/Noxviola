//! On-demand, proxy-aware exit-IP and local MaxMind lookup.
//! No background update thread and no direct-network fallback for proxy requests.
use crate::config::{GeoLocation, ProxyConfig};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{net::IpAddr, path::Path, time::Duration};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GeoIpError {
    #[error("invalid GeoIP configuration")]
    Configuration,
    #[error("exit-IP resolution timed out")]
    Timeout,
    #[error("none of the configured services supplied a globally routable exit IP")]
    Unresolved,
    #[error("local GeoIP database lookup failed: {0}")]
    Database(String),
    #[error("exit IP has no timezone in the supplied database")]
    MissingTimezone,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GeoIpOptions {
    pub endpoints: Vec<String>,
    /// Zero disables the resolution deadline, matching the upstream API.
    pub timeout_seconds: u64,
}
impl Default for GeoIpOptions {
    fn default() -> Self {
        Self {
            endpoints: vec![
                "https://api.ipify.org".into(),
                "https://checkip.amazonaws.com".into(),
                "https://ifconfig.me/ip".into(),
            ],
            timeout_seconds: 20,
        }
    }
}

pub async fn resolve_exit_ip(
    proxy: Option<&ProxyConfig>,
    options: &GeoIpOptions,
) -> Result<IpAddr, GeoIpError> {
    resolve_exit_ip_with_timeout(
        proxy,
        &options.endpoints,
        (options.timeout_seconds != 0).then(|| Duration::from_secs(options.timeout_seconds)),
    )
    .await
}

/// Parse CloakBrowser's timeout format: finite fractional seconds, with zero or
/// negative values meaning no deadline. Invalid values keep the 20s default.
/// The parser is separate from environment access for deterministic callers.
pub fn parse_timeout_seconds(value: Option<&str>) -> Option<Duration> {
    let default = Some(Duration::from_secs(20));
    let Some(seconds) = value.and_then(|value| value.trim().parse::<f64>().ok()) else {
        return default;
    };
    if !seconds.is_finite() {
        return default;
    }
    if seconds <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds)
        .map(|duration| Some(duration.max(Duration::from_nanos(1))))
        .unwrap_or(default)
}

/// The Noxviola spelling takes precedence over the upstream compatibility
/// spelling. Environment values are not logged or included in errors.
pub fn timeout_from_environment() -> Option<Duration> {
    let value = std::env::var("NOXVIOLA_GEOIP_TIMEOUT_SECONDS")
        .or_else(|_| std::env::var("CLOAKBROWSER_GEOIP_TIMEOUT_SECONDS"))
        .ok();
    parse_timeout_seconds(value.as_deref())
}

/// Wrapper-compatible convenience entry point using the standard echo services
/// and the environment's fractional timeout setting.
pub async fn resolve_proxy_exit_ip(proxy: Option<&ProxyConfig>) -> Result<IpAddr, GeoIpError> {
    resolve_exit_ip_with_timeout(
        proxy,
        &GeoIpOptions::default().endpoints,
        timeout_from_environment(),
    )
    .await
}

/// Resolve timezone, locale and the exact egress IP with a caller-selected City
/// database. The database lookup runs off the asynchronous I/O executor.
pub async fn resolve_proxy_geo(
    proxy: Option<&ProxyConfig>,
    database: impl AsRef<Path>,
) -> Result<GeoLocation, GeoIpError> {
    let ip = resolve_proxy_exit_ip(proxy).await?;
    let database = database.as_ref().to_owned();
    tokio::task::spawn_blocking(move || lookup_database(&database, ip))
        .await
        .map_err(|_| GeoIpError::Database("database worker stopped".into()))?
}

/// Resolve through the selected proxy under one optional absolute deadline.
/// None disables the deadline; Some(0) represents an already-expired deadline.
pub async fn resolve_exit_ip_with_timeout(
    proxy: Option<&ProxyConfig>,
    endpoints: &[String],
    timeout: Option<Duration>,
) -> Result<IpAddr, GeoIpError> {
    crate::init_tls();
    if endpoints.is_empty() {
        return Err(GeoIpError::Configuration);
    }
    if timeout == Some(Duration::ZERO) {
        return Err(GeoIpError::Timeout);
    }
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if let Some(proxy) = proxy {
        let url = proxy
            .authenticated_url()
            .map_err(|_| GeoIpError::Configuration)?;
        let mut url = url;
        // SOCKS hostname resolution must happen at the proxy, not at the host.
        if url.scheme() == "socks5" {
            url.set_scheme("socks5h")
                .map_err(|_| GeoIpError::Configuration)?;
        }
        builder = builder
            .proxy(reqwest::Proxy::all(url.as_str()).map_err(|_| GeoIpError::Configuration)?);
    }
    for endpoint in endpoints {
        let url = url::Url::parse(endpoint).map_err(|_| GeoIpError::Configuration)?;
        let local_fixture = match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if (url.scheme() != "https" && !(url.scheme() == "http" && local_fixture))
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(GeoIpError::Configuration);
        }
    }
    let client = builder.build().map_err(|_| GeoIpError::Configuration)?;
    let work = async {
        for endpoint in endpoints {
            let Ok(response) = client.get(endpoint).send().await else {
                continue;
            };
            if !response.status().is_success() || response.content_length().is_some_and(|n| n > 128)
            {
                continue;
            }
            let mut stream = response.bytes_stream();
            let mut body = Vec::new();
            let mut invalid = false;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(chunk) if body.len() + chunk.len() <= 128 => body.extend_from_slice(&chunk),
                    _ => {
                        invalid = true;
                        break;
                    }
                }
            }
            if invalid {
                continue;
            }
            if let Ok(text) = std::str::from_utf8(&body)
                && let Ok(ip) = text.trim().parse::<IpAddr>()
                && is_public_ip(ip)
            {
                return Ok(ip);
            }
        }
        Err(GeoIpError::Unresolved)
    };
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| GeoIpError::Timeout)?,
        None => work.await,
    }
}

/// Conservative public-address classification; private proxy hosts are never
/// mistaken for the external exit. IPv4-mapped IPv6 is classified as IPv4.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_unspecified()
                || a == 0
                || a >= 240
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && (c == 0 || c == 2))
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let segments = ip.segments();
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] == 0x2001 && segments[1] < 0x0200)
                || (segments[0] == 0x0100 && segments[1] == 0)
                || segments[0] == 0
                || segments[0] & 0xe000 != 0x2000)
        }
    }
}

pub fn lookup_database(path: &Path, ip: IpAddr) -> Result<GeoLocation, GeoIpError> {
    let reader =
        maxminddb::Reader::open_readfile(path).map_err(|e| GeoIpError::Database(e.to_string()))?;
    let city: Option<maxminddb::geoip2::City> = reader
        .lookup(ip)
        .map_err(|e| GeoIpError::Database(e.to_string()))?;
    let city = city.ok_or_else(|| GeoIpError::Database("no matching network".into()))?;
    let timezone = city
        .location
        .and_then(|l| l.time_zone)
        .ok_or(GeoIpError::MissingTimezone)?;
    timezone
        .parse::<chrono_tz::Tz>()
        .map_err(|_| GeoIpError::Database("database returned an invalid IANA timezone".into()))?;
    let country = city.country.and_then(|c| c.iso_code);
    Ok(GeoLocation {
        timezone: Some(timezone.to_owned()),
        locale: Some(country_locale(country.unwrap_or("")).to_owned()),
        exit_ip: Some(ip),
    })
}

/// Upstream's country-to-locale defaults. Language remains caller-overridable.
pub fn country_locale(country: &str) -> &'static str {
    match country {
        "US" => "en-US",
        "GB" => "en-GB",
        "AU" => "en-AU",
        "CA" => "en-CA",
        "NZ" => "en-NZ",
        "IE" => "en-IE",
        "ZA" => "en-ZA",
        "SG" => "en-SG",
        "DE" => "de-DE",
        "AT" => "de-AT",
        "CH" => "de-CH",
        "FR" => "fr-FR",
        "BE" => "fr-BE",
        "ES" => "es-ES",
        "MX" => "es-MX",
        "AR" => "es-AR",
        "CO" => "es-CO",
        "CL" => "es-CL",
        "BR" => "pt-BR",
        "PT" => "pt-PT",
        "IT" => "it-IT",
        "NL" => "nl-NL",
        "JP" => "ja-JP",
        "KR" => "ko-KR",
        "CN" => "zh-CN",
        "TW" => "zh-TW",
        "HK" => "zh-HK",
        "RU" => "ru-RU",
        "UA" => "uk-UA",
        "PL" => "pl-PL",
        "CZ" => "cs-CZ",
        "RO" => "ro-RO",
        "IL" => "he-IL",
        "TR" => "tr-TR",
        "SA" => "ar-SA",
        "AE" => "ar-AE",
        "EG" => "ar-EG",
        "IN" => "hi-IN",
        "ID" => "id-ID",
        "PH" => "en-PH",
        "TH" => "th-TH",
        "VN" => "vi-VN",
        "MY" => "ms-MY",
        "SE" => "sv-SE",
        "NO" => "nb-NO",
        "DK" => "da-DK",
        "FI" => "fi-FI",
        "GR" => "el-GR",
        "HU" => "hu-HU",
        "BG" => "bg-BG",
        "SI" => "sl-SI",
        "SK" => "sk-SK",
        "HR" => "hr-HR",
        "RS" => "sr-RS",
        "LT" => "lt-LT",
        "LV" => "lv-LV",
        "EE" => "et-EE",
        "IS" => "is-IS",
        "LU" => "fr-LU",
        "MT" => "en-MT",
        "CY" => "el-CY",
        "MD" => "ro-MD",
        "BY" => "ru-BY",
        "GE" => "ka-GE",
        "AL" => "sq-AL",
        "MK" => "mk-MK",
        "BA" => "bs-BA",
        "PE" => "es-PE",
        "VE" => "es-VE",
        "EC" => "es-EC",
        "UY" => "es-UY",
        "CR" => "es-CR",
        "DO" => "es-DO",
        "GT" => "es-GT",
        "BO" => "es-BO",
        "PY" => "es-PY",
        "PK" => "en-PK",
        "BD" => "bn-BD",
        "LK" => "si-LK",
        "KZ" => "ru-KZ",
        "IR" => "fa-IR",
        "IQ" => "ar-IQ",
        "JO" => "ar-JO",
        "LB" => "ar-LB",
        "KW" => "ar-KW",
        "QA" => "ar-QA",
        "OM" => "ar-OM",
        "BH" => "ar-BH",
        "NG" => "en-NG",
        "KE" => "en-KE",
        "MA" => "fr-MA",
        "DZ" => "ar-DZ",
        "TN" => "ar-TN",
        "GH" => "en-GH",
        "AM" => "hy-AM",
        "AZ" => "az-AZ",
        "UZ" => "uz-UZ",
        "KG" => "ky-KG",
        "TJ" => "tg-TJ",
        "TM" => "tk-TM",
        "ME" => "sr-ME",
        "XK" => "sq-XK",
        "LI" => "de-LI",
        "MC" => "fr-MC",
        "AD" => "ca-AD",
        "MM" => "my-MM",
        "KH" => "km-KH",
        "LA" => "lo-LA",
        "MN" => "mn-MN",
        "BN" => "ms-BN",
        "MO" => "zh-MO",
        "YE" => "ar-YE",
        "SY" => "ar-SY",
        "PS" => "ar-PS",
        "LY" => "ar-LY",
        "ET" => "am-ET",
        "TZ" => "sw-TZ",
        "UG" => "en-UG",
        "SN" => "fr-SN",
        "CI" => "fr-CI",
        "CM" => "fr-CM",
        "AO" => "pt-AO",
        "MZ" => "pt-MZ",
        "ZM" => "en-ZM",
        "ZW" => "en-ZW",
        "HN" => "es-HN",
        "NI" => "es-NI",
        "SV" => "es-SV",
        "PA" => "es-PA",
        "JM" => "en-JM",
        "TT" => "en-TT",
        "PR" => "es-PR",
        "SC" => "en-SC",
        _ => "en-US",
    }
}

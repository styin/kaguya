use std::net::IpAddr;

pub fn endpoint_is_loopback(endpoint: &str) -> bool {
    let url = match reqwest::Url::parse(endpoint) {
        Ok(url) if url.host_str().is_some() => url,
        _ => match reqwest::Url::parse(&format!("http://{endpoint}")) {
            Ok(url) => url,
            Err(_) => return false,
        },
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = host.strip_suffix('.').unwrap_or(host);

    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

pub fn client_builder_for_endpoint(endpoint: &str) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    if endpoint_is_loopback(endpoint) {
        builder.no_proxy()
    } else {
        builder
    }
}

pub fn client_for_endpoint(endpoint: &str) -> reqwest::Client {
    client_builder_for_endpoint(endpoint)
        .build()
        .expect("HTTP client configuration should be valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_loopback_endpoints_without_classifying_remote_hosts() {
        for endpoint in [
            "http://127.0.0.1:1234",
            "http://127.20.30.40:1234",
            "http://LOCALHOST:1234",
            "http://localhost.:1234",
            "http://[::1]:1234",
            "127.0.0.1:1234",
            "localhost:1234",
            "[::1]:1234",
        ] {
            assert!(endpoint_is_loopback(endpoint), "{endpoint}");
        }

        for endpoint in [
            "http://192.0.2.1:1234",
            "https://model.example:1234",
            "not a URL",
        ] {
            assert!(!endpoint_is_loopback(endpoint), "{endpoint}");
        }
    }
}

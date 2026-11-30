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
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    const CHILD_MODE: &str = "KAGUYA_LOOPBACK_PROXY_TEST_CHILD";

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

    #[tokio::test]
    async fn loopback_clients_bypass_proxy_while_remote_clients_keep_it() {
        if std::env::var_os(CHILD_MODE).is_some() {
            let direct = std::env::var("KAGUYA_PROXY_TEST_DIRECT_URL").unwrap();
            let remote = std::env::var("KAGUYA_PROXY_TEST_REMOTE_URL").unwrap();

            let direct_body = tokio::time::timeout(Duration::from_secs(5), async {
                client_for_endpoint(&direct)
                    .get(&direct)
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
            })
            .await
            .expect("loopback request should complete directly");
            assert_eq!(direct_body, "direct");

            let remote_body = tokio::time::timeout(Duration::from_secs(5), async {
                client_for_endpoint(&remote)
                    .get(&remote)
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
            })
            .await
            .expect("remote request should use the configured proxy");
            assert_eq!(remote_body, "proxy");
            return;
        }

        let direct_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let direct_url = format!("http://{}/direct", direct_listener.local_addr().unwrap());
        let direct_server = thread::spawn(move || serve_one(direct_listener, "direct", None));

        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
        let remote_url = "http://remote.invalid:1234/remote".to_string();
        let (request_tx, request_rx) = mpsc::channel();
        let proxy_server =
            thread::spawn(move || serve_one(proxy_listener, "proxy", Some(request_tx)));

        let executable = std::env::current_exe().unwrap();
        let output = Command::new(executable)
            .args([
                "--exact",
                "net::tests::loopback_clients_bypass_proxy_while_remote_clients_keep_it",
                "--nocapture",
            ])
            .env(CHILD_MODE, "1")
            .env("KAGUYA_PROXY_TEST_DIRECT_URL", &direct_url)
            .env("KAGUYA_PROXY_TEST_REMOTE_URL", &remote_url)
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env("HTTPS_PROXY", &proxy_url)
            .env("https_proxy", &proxy_url)
            .env("ALL_PROXY", &proxy_url)
            .env("all_proxy", &proxy_url)
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
            .unwrap();

        direct_server.join().unwrap();
        proxy_server.join().unwrap();
        assert!(
            output.status.success(),
            "child test failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let proxied_request = request_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("remote endpoint should reach the proxy");
        assert!(
            proxied_request.starts_with("GET http://remote.invalid:1234/remote "),
            "unexpected proxy request: {proxied_request}"
        );
    }

    fn serve_one(listener: TcpListener, body: &str, request_tx: Option<mpsc::Sender<String>>) {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for HTTP request"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("failed to accept HTTP request: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = [0; 4096];
        let length = stream.read(&mut request).unwrap();
        if let Some(request_tx) = request_tx {
            let line = String::from_utf8_lossy(&request[..length])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            request_tx.send(line).unwrap();
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).unwrap();
    }
}

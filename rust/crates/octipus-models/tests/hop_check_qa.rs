//! Regression coverage for the merged name/pre-resolved egress protocol.
use octipus_models::ssrf::{Request, fetch_guarded_response_with};
use std::io;
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn get() -> Request {
    Request {
        method: "GET".into(),
        headers: Vec::new(),
        body: None,
    }
}

#[tokio::test]
async fn successful_redirect_checks_each_name_then_its_single_pinned_answer() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // JoinSet aborts the fixture on every early return/panic as well as teardown.
    let mut server = tokio::task::JoinSet::new();
    server.spawn(async move {
        for path in ["/start", "/finish"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut buf = [0; 1024];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buf[..n]);
            }
            assert!(String::from_utf8_lossy(&request).starts_with(&format!("GET {path} ")));
            let response = if path == "/start" {
                format!("HTTP/1.1 302 Found\r\nLocation: http://finish.invalid:{port}/finish\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
            };
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let events = Mutex::new(Vec::new());
    let resolve = |host: String| {
        events.lock().unwrap().push(format!("dns:{host}"));
        std::future::ready(Ok(vec!["127.0.0.1".parse().unwrap()]))
    };
    let check = |url: &str, addresses: Option<&[IpAddr]>| {
        let host = url::Url::parse(url).unwrap().host_str().unwrap().to_owned();
        events.lock().unwrap().push(format!(
            "{}:{host}",
            if addresses.is_none() {
                "name"
            } else {
                "resolved"
            }
        ));
        if let Some(addresses) = addresses {
            assert_eq!(addresses, &["127.0.0.1".parse::<IpAddr>().unwrap()]);
        }
        Ok(())
    };
    let request = get();
    let url = format!("http://start.invalid:{port}/start");
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fetch_guarded_response_with(&url, &request, 1, &resolve, |_| false, &check),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");
    server.join_next().await.unwrap().unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "name:start.invalid",
            "dns:start.invalid",
            "resolved:start.invalid",
            "name:finish.invalid",
            "dns:finish.invalid",
            "resolved:finish.invalid",
        ]
    );
}

#[tokio::test]
async fn name_denial_prevents_even_the_first_dns_lookup() {
    let lookups = AtomicUsize::new(0);
    let resolve = |_: String| {
        lookups.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(vec!["192.0.2.1".parse().unwrap()]))
    };
    let calls = Mutex::new(Vec::new());
    let check = |url: &str, addresses: Option<&[IpAddr]>| {
        calls
            .lock()
            .unwrap()
            .push((url.to_owned(), addresses.map(<[_]>::to_vec)));
        Err("name refused".to_owned())
    };
    let url = "https://denied.invalid/image.png";
    let result = fetch_guarded_response_with(url, &get(), 5, &resolve, |_| false, &check).await;
    assert_eq!(result.err().as_deref(), Some("name refused"));
    assert_eq!(lookups.load(Ordering::SeqCst), 0);
    assert_eq!(*calls.lock().unwrap(), vec![(url.to_owned(), None)]);
}

#[tokio::test]
async fn resolved_denial_sees_every_answer_once_before_any_connection() {
    let answers: Vec<IpAddr> = vec!["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()];
    let events = Mutex::new(Vec::new());
    let resolve = |host: String| {
        assert_eq!(host, "mixed.invalid");
        events.lock().unwrap().push("resolve");
        std::future::ready(Ok(answers.clone()))
    };
    let check = |_: &str, addresses: Option<&[IpAddr]>| {
        if let Some(addresses) = addresses {
            events.lock().unwrap().push("resolved");
            assert_eq!(addresses, answers);
            Err("address refused".into())
        } else {
            events.lock().unwrap().push("name");
            Ok(())
        }
    };
    let result = fetch_guarded_response_with(
        "https://mixed.invalid/",
        &get(),
        5,
        &resolve,
        |_| panic!("guard ran after policy refusal"),
        &check,
    )
    .await;
    assert_eq!(result.err().as_deref(), Some("address refused"));
    assert_eq!(*events.lock().unwrap(), vec!["name", "resolve", "resolved"]);
}

#[tokio::test]
async fn ip_literals_skip_dns_but_keep_both_policy_checks() {
    for (url, address) in [
        ("https://192.0.2.1/", "192.0.2.1"),
        ("https://[2001:db8::1]/", "2001:db8::1"),
    ] {
        let calls = Mutex::new(Vec::new());
        let resolve = |_: String| -> std::future::Ready<io::Result<Vec<IpAddr>>> {
            panic!("literal must not resolve")
        };
        let check = |_: &str, addresses: Option<&[IpAddr]>| {
            calls.lock().unwrap().push(addresses.map(<[_]>::to_vec));
            addresses.map_or(Ok(()), |_| Err("literal refused".into()))
        };
        let result = fetch_guarded_response_with(url, &get(), 0, &resolve, |_| false, &check).await;
        assert_eq!(result.err().as_deref(), Some("literal refused"));
        assert_eq!(
            *calls.lock().unwrap(),
            vec![None, Some(vec![address.parse().unwrap()])]
        );
    }
}

#[tokio::test]
async fn empty_and_failed_dns_answers_fail_closed_without_another_lookup() {
    for failed in [false, true] {
        let lookups = AtomicUsize::new(0);
        let calls = Mutex::new(Vec::new());
        let resolve = |_: String| {
            lookups.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if failed {
                Err(io::Error::other("fixture DNS failure"))
            } else {
                Ok(Vec::new())
            })
        };
        let check = |_: &str, addresses: Option<&[IpAddr]>| {
            calls.lock().unwrap().push(addresses.map(<[_]>::to_vec));
            Ok(())
        };
        let result = fetch_guarded_response_with(
            "https://empty.invalid/",
            &get(),
            5,
            &resolve,
            |_| false,
            &check,
        )
        .await;
        assert_eq!(
            result.err().as_deref(),
            Some("URL blocked (SSRF guard): Could not resolve hostname: empty.invalid")
        );
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
        assert_eq!(*calls.lock().unwrap(), vec![None, Some(Vec::new())]);
    }
}

#[tokio::test]
async fn malformed_urls_retain_guard_errors_without_dns() {
    for (url, reason) in [
        ("not a url", "Invalid URL"),
        ("file:///image.png", "Disallowed scheme: file:"),
    ] {
        let resolve = |_: String| -> std::future::Ready<io::Result<Vec<IpAddr>>> {
            panic!("invalid URL must not resolve")
        };
        let calls = Mutex::new(Vec::new());
        let check = |_: &str, addresses: Option<&[IpAddr]>| {
            calls.lock().unwrap().push(addresses.map(<[_]>::to_vec));
            Ok(())
        };
        let result = fetch_guarded_response_with(url, &get(), 0, &resolve, |_| false, &check).await;
        assert_eq!(
            result.err(),
            Some(format!("URL blocked (SSRF guard): {reason}"))
        );
        assert_eq!(*calls.lock().unwrap(), vec![None]);
    }
}

#[tokio::test]
async fn benchmark_name_denials_without_network_or_timing_threshold() {
    let start = std::time::Instant::now();
    for _ in 0..1000 {
        let resolve = |_: String| -> std::future::Ready<io::Result<Vec<IpAddr>>> {
            panic!("denied name must not resolve")
        };
        let result = fetch_guarded_response_with(
            "https://denied.invalid/",
            &get(),
            5,
            &resolve,
            |_| false,
            &|_, _| Err("policy refused".into()),
        )
        .await;
        assert_eq!(result.err().as_deref(), Some("policy refused"));
    }
    eprintln!("1000 isolated name denials: {:?}", start.elapsed());
}

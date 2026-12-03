//! Isolated HOME plus loopback HTTP/WebSocket peers; never contacts a real issuer.
use super::switch_tests::{account, quiet, receive, socket_pair};
use super::*;
use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CHILD_ENV: &str = "CODEX_SWITCH_TEST_AUTH_REFRESH";

#[tokio::test]
async fn external_refresh_protocol() {
    if let Ok(case) = std::env::var(CHILD_ENV) {
        run_case(&case).await;
        return;
    }
    for case in [
        "success",
        "unchanged",
        "timeout",
        "store-lock",
        "already-rotated",
        "identity",
        "pending",
        "redirect",
    ] {
        let home =
            std::env::temp_dir().join(format!("codex-switch-refresh-test-{}", Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let release_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let release_address = release_listener.local_addr().unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let mock = tokio::spawn(serve_refresh(listener, release_listener, case.to_string()));
        let output = timeout(
            Duration::from_secs(30),
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::auth_refresh_tests::external_refresh_protocol",
                    "--nocapture",
                ])
                .env(CHILD_ENV, case)
                .env("HOME", &home)
                .env("CODEX_HOME", home.join(".codex"))
                .env("CODEX_REFRESH_TOKEN_URL_OVERRIDE", endpoint)
                .env(
                    "CODEX_SWITCH_TEST_REFRESH_RELEASE",
                    release_address.to_string(),
                )
                .env("NO_PROXY", "127.0.0.1")
                .env("no_proxy", "127.0.0.1")
                .env_remove("CODEX_SWITCH_HOME")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        fs::remove_dir_all(&home).unwrap();
        assert!(
            output.status.success(),
            "{case}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if matches!(case, "already-rotated" | "identity" | "pending") {
            assert!(!mock.is_finished(), "unexpected OAuth request for {case}");
            mock.abort();
        } else {
            timeout(Duration::from_secs(3), mock)
                .await
                .unwrap()
                .unwrap();
        }
    }
}

async fn serve_refresh(listener: TcpListener, release_listener: TcpListener, case: String) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut bytes = Vec::new();
    let request = loop {
        let mut chunk = [0; 4096];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&bytes);
        if let Some((headers, body)) = text.split_once("\r\n\r\n") {
            let len: usize = headers
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|n| n.trim().parse().unwrap())
                })
                .unwrap();
            if body.len() >= len {
                break serde_json::from_str::<Value>(&body[..len]).unwrap();
            }
        }
    };
    assert_eq!(request["client_id"], "custom-client");
    assert_eq!(request["refresh_token"], "synthetic-refresh-running");
    if matches!(case.as_str(), "success" | "timeout") {
        // The child releases only after its concurrency/deadline assertions.
        // A separate listener makes signal and OAuth arrival ordering irrelevant.
        let (mut release, _) = release_listener.accept().await.unwrap();
        assert_eq!(release.read_u8().await.unwrap(), 1);
    }
    let response = if case == "redirect" {
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            listener.local_addr().unwrap()
        )
    } else {
        let body = if case == "unchanged" {
            json!({"refresh_token":"rotated"})
        } else {
            json!({"access_token":"synthetic-new-access", "refresh_token":"rotated"})
        }
        .to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    stream.write_all(response.as_bytes()).await.unwrap();
    if case == "redirect" {
        assert!(
            timeout(Duration::from_millis(500), listener.accept())
                .await
                .is_err(),
            "refresh followed a redirect"
        );
    }
}

async fn run_case(case: &str) {
    let slow = matches!(case, "timeout" | "store-lock");
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    assert!(home.starts_with(std::env::temp_dir()));
    assert!(
        home.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("codex-switch-refresh-test-")
    );
    assert_eq!(store::config_dir().unwrap(), home.join(".codex-switch"));
    let mut running = account("running");
    // Explicitly unexpired: unauthorized must force exchange despite normal age policy.
    if let AuthData::ChatGPT {
        access_token,
        metadata,
        ..
    } = &mut running.auth_data
    {
        *access_token = format!(
            "e30.{}.c2ln",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"exp":(Utc::now()+chrono::Duration::hours(1)).timestamp()}).to_string()
            )
        )
        .into();
        *metadata = crate::types::ChatGptAuthMetadata {
            oauth_provenance: Some(crate::types::AccountOAuthProvenance {
                issuer: "https://issuer.example.test".into(),
                client_id: "custom-client".into(),
            }),
            login_owner_id: Some("original-owner".into()),
        };
    }
    store::add_account(account("other-user")).unwrap();
    let running = store::add_account(running).unwrap();
    let replacement = store::add_account(account("replacement")).unwrap();
    // Model a manually edited/legacy store with two users in one workspace.
    // Normal import currently deduplicates by workspace, but refresh must still
    // use the known local ID rather than accidentally taking the first entry.
    let mut fixture = store::load_accounts().unwrap();
    if let AuthData::ChatGPT { account_id, .. } = &mut fixture.accounts[0].auth_data {
        *account_id = Some("running".into());
    }
    store::write_private_file(
        &store::accounts_file().unwrap(),
        &serde_json::to_string(&fixture).unwrap(),
    )
    .unwrap();
    auth_json::write_account_auth(&replacement).unwrap();
    let original_disk_auth = fs::read(auth_json::codex_auth_file().unwrap()).unwrap();

    let (mut tui, proxy_client) = socket_pair().await;
    let (proxy_server, mut server) = socket_pair().await;
    let (commands, mut command_rx) = mpsc::channel(4);
    let (background, _background_rx) = mpsc::channel(4);
    let (runtime_auth, runtime_rx) = watch::channel(RuntimeAuthState::new(Instant::now()));
    let mut state = ProxyState::new(
        background,
        shared_runtime_auto_switch_coordinator(),
        runtime_auth,
    );
    let payload = external_auth_payload_from_fresh_account(running.clone()).unwrap();
    let original_loaded = runtime_loaded_auth_from_account_and_payload(&running, &payload);
    state.set_runtime_loaded_auth(original_loaded.clone());
    if case == "pending" {
        state.pending_login_account_id = Some(replacement.id.clone());
    }
    if case == "already-rotated" {
        let mut newer = running.clone();
        if let AuthData::ChatGPT { access_token, .. } = &mut newer.auth_data {
            *access_token = "synthetic-new-access".into();
        }
        let mut fixture = store::load_accounts().unwrap();
        *fixture
            .accounts
            .iter_mut()
            .find(|a| a.id == running.id)
            .unwrap() = newer;
        store::write_private_file(
            &store::accounts_file().unwrap(),
            &serde_json::to_string(&fixture).unwrap(),
        )
        .unwrap();
    }
    let mut store_lock = (case == "store-lock").then(|| {
        crate::store_lock::acquire_accounts_file_lock(&home.join(".codex-switch/accounts.lock"))
            .unwrap()
    });
    let task = tokio::spawn(async move {
        proxy_websockets(proxy_client, proxy_server, &mut state, &mut command_rx).await
    });
    send_json(&mut tui, json!({"method":"initialized"}))
        .await
        .unwrap();
    receive(&mut server).await;
    send_json(&mut server, json!({"method":"turn/started","params":{"threadId":"root","turn":{"id":"turn","status":"inProgress"}}})).await.unwrap();
    receive(&mut tui).await;
    let mut request = json!({"id":"refresh","method":"account/chatgptAuthTokens/refresh","params":{"reason":"unauthorized"}});
    if case == "identity" {
        request["params"]["previousAccountId"] = "wrong-account".into();
    }
    let started = Instant::now();
    send_json(&mut server, request).await.unwrap();

    if case == "success" || slow {
        // Proxy traffic remains live during refresh and an overlapping callback is bounded.
        send_json(&mut server, json!({"id":"overlap","method":"account/chatgptAuthTokens/refresh","params":{"reason":"unauthorized"}})).await.unwrap();
        let overlap = receive(&mut server).await;
        assert_eq!(overlap["id"], "overlap");
        assert!(overlap.get("error").is_some());
        send_json(&mut tui, json!({"id":"traffic","method":"config/read"}))
            .await
            .unwrap();
        assert_eq!(receive(&mut server).await["id"], "traffic");
        send_json(&mut server, json!({"id":"traffic","result":{}}))
            .await
            .unwrap();
        assert_eq!(receive(&mut tui).await["id"], "traffic");
        send_json(
            &mut tui,
            json!({"id":"approval","result":{"decision":"accept"}}),
        )
        .await
        .unwrap();
        assert_eq!(receive(&mut server).await["id"], "approval");
        let (done, rx) = oneshot::channel();
        commands
            .send(RuntimeCommand::LoginPreparedAccount(
                RuntimeLoginCommand::fire_and_forget(
                    prepare_login_from_fresh_account(replacement.clone()).unwrap(),
                )
                .with_completion(done),
            ))
            .await
            .unwrap();
        assert!(matches!(rx.await.unwrap(), RuntimeLoginResult::Deferred(_)));
    }
    if case == "success" {
        release_refresh().await;
    }
    let reply = if slow {
        let frame = timeout(Duration::from_secs(10), server.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(8));
        assert!(started.elapsed() < Duration::from_millis(9800));
        message_json(&frame).unwrap().unwrap()
    } else {
        receive(&mut server).await
    };
    assert_eq!(reply["id"], "refresh");
    if matches!(case, "success" | "already-rotated") {
        assert_eq!(reply["result"]["accessToken"], "synthetic-new-access");
        assert_eq!(reply["result"]["chatgptAccountId"], "running");
    } else {
        assert!(reply.get("error").is_some(), "{reply}");
        assert!(!reply.to_string().contains("synthetic-refresh"));
    }
    if slow {
        drop(store_lock.take());
        if case == "timeout" {
            release_refresh().await;
        }
        timeout(Duration::from_secs(5), async {
            loop {
                let current = store::get_account_by_selector(&running.id).unwrap();
                if let AuthData::ChatGPT { refresh_token, .. } = current.auth_data
                    && refresh_token.expose_secret() == "rotated"
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            runtime_rx.borrow().loaded.as_ref(),
            Some(&original_loaded),
            "late result must not pretend it was installed"
        );
        quiet(&mut server).await;
    }
    if matches!(case, "success" | "unchanged") || slow {
        let stored = store::get_account_by_selector(&running.id).unwrap();
        let AuthData::ChatGPT {
            refresh_token,
            metadata,
            ..
        } = stored.auth_data
        else {
            panic!()
        };
        assert_eq!(refresh_token.expose_secret(), "rotated");
        assert_eq!(metadata.login_owner_id.as_deref(), Some("original-owner"));
        assert!(
            metadata.oauth_provenance.is_none(),
            "different explicit endpoint clears provenance"
        );
    }
    assert_eq!(
        fs::read(auth_json::codex_auth_file().unwrap()).unwrap(),
        original_disk_auth
    );
    tui.close(None).await.unwrap();
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

async fn release_refresh() {
    let address = std::env::var("CODEX_SWITCH_TEST_REFRESH_RELEASE").unwrap();
    let mut release = TcpStream::connect(address).await.unwrap();
    release.write_u8(1).await.unwrap();
}

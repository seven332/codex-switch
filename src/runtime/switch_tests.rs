//! Runs the real proxy loop over local WebSocket pairs with synthetic accounts.
//! A subprocess isolates HOME/CODEX_HOME from other tests and the user's files.
use super::*;
use crate::types::NewChatGptAccount;
use base64::Engine;
use tokio_tungstenite::tungstenite::protocol::Role;

const CHILD_ENV: &str = "CODEX_SWITCH_TEST_DEFERRED_PROXY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Success,
    Supersede,
    Reject,
    RevertDuringLogin,
    UpgradeNoticeDuringLogin,
    AddNoticeDuringLogin,
    NoticeAfterLogin,
    NewGenerationDuringLogin,
    ReconcileStaleLogin,
    ReconcileStaleDeferred,
}

pub(super) fn account(name: &str) -> StoredAccount {
    let claims = json!({"https://api.openai.com/auth":{
        "chatgpt_account_id":name,"chatgpt_user_id":name,"chatgpt_plan_type":"pro"}});
    let id_token = format!(
        "e30.{}.c2ln",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    StoredAccount::new_chatgpt(NewChatGptAccount {
        metadata: Default::default(),
        name: name.into(),
        email: None,
        plan_type: Some("pro".into()),
        chatgpt_user_id: Some(name.into()),
        chatgpt_account_is_fedramp: false,
        token_last_refresh_at: Utc::now(),
        subscription_expires_at: None,
        id_token: id_token.into(),
        access_token: format!("synthetic-access-{name}").into(),
        refresh_token: format!("synthetic-refresh-{name}").into(),
        account_id: Some(name.into()),
    })
}

pub(super) async fn socket_pair() -> (WsStream, ProxyClientStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, server) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let client = client.unwrap();
    let (server, _) = server.unwrap();
    client.set_nodelay(true).unwrap();
    server.set_nodelay(true).unwrap();
    (
        WebSocketStream::from_raw_socket(MaybeTlsStream::Plain(client), Role::Client, None).await,
        WebSocketStream::from_raw_socket(server, Role::Server, None).await,
    )
}

pub(super) async fn receive<S>(socket: &mut S) -> Value
where
    S: futures_util::Stream<
            Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    let message = timeout(Duration::from_secs(3), socket.next())
        .await
        .expect("message deadline")
        .expect("socket open")
        .expect("valid frame");
    message_json(&message).unwrap().expect("JSON frame")
}

pub(super) async fn quiet<S>(socket: &mut S)
where
    S: futures_util::Stream + Unpin,
{
    assert!(
        timeout(Duration::from_millis(40), socket.next())
            .await
            .is_err(),
        "unexpected early proxy message"
    );
}

async fn command(tx: &mpsc::Sender<RuntimeCommand>, account: &StoredAccount) -> RuntimeLoginResult {
    submit_command(
        tx,
        RuntimeLoginCommand::fire_and_forget(
            prepare_login_from_fresh_account(account.clone()).unwrap(),
        ),
    )
    .await
}

async fn submit_command(
    tx: &mpsc::Sender<RuntimeCommand>,
    command: RuntimeLoginCommand,
) -> RuntimeLoginResult {
    let (completion, result) = oneshot::channel();
    tx.send(RuntimeCommand::LoginPreparedAccount(
        command.with_completion(completion),
    ))
    .await
    .unwrap();
    timeout(Duration::from_secs(3), result)
        .await
        .unwrap()
        .unwrap()
}

async fn scenario(a: &StoredAccount, b: &StoredAccount, c: &StoredAccount, case: Case) {
    auth_json::write_account_auth(b).unwrap();
    let (mut tui, proxy_client) = socket_pair().await;
    let (proxy_server, mut server) = socket_pair().await;
    let (commands, mut command_rx) = mpsc::channel(4);
    let (background, _background_rx) = mpsc::channel(4);
    let (runtime_auth, _) = watch::channel(RuntimeAuthState::new(Instant::now()));
    let coordinator = shared_runtime_auto_switch_coordinator();
    let mut state = ProxyState::new(background.clone(), coordinator.clone(), runtime_auth);
    let payload = external_auth_payload_from_fresh_account(a.clone()).unwrap();
    state.set_runtime_loaded_auth(runtime_loaded_auth_from_account_and_payload(a, &payload));
    let task = tokio::spawn(async move {
        proxy_websockets(proxy_client, proxy_server, &mut state, &mut command_rx).await
    });
    send_json(&mut tui, json!({"method":"initialized"}))
        .await
        .unwrap();
    assert_eq!(receive(&mut server).await["method"], "initialized");
    send_json(
        &mut tui,
        json!({"id":1,"method":"turn/start","params":{"threadId":"root"}}),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut server).await["method"], "turn/start");
    assert!(matches!(
        command(&commands, b).await,
        RuntimeLoginResult::Deferred(_)
    ));
    // A submitted start blocks login even before the start response/notification.
    quiet(&mut server).await;
    send_json(
        &mut server,
        json!({"id":1,"result":{"turn":{"id":"turn","status":"inProgress"}}}),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut tui).await["id"], 1);
    quiet(&mut server).await;

    let selected = if case == Case::Supersede {
        auth_json::write_account_auth(c).unwrap();
        assert!(matches!(
            command(&commands, c).await,
            RuntimeLoginResult::Deferred(_)
        ));
        // A stale command cannot displace the latest valid intent.
        assert_eq!(command(&commands, b).await, RuntimeLoginResult::Stale);
        c
    } else {
        b
    };
    // Duplicate intents do not lose the successful-switch notification.
    let mut notified = RuntimeLoginCommand::fire_and_forget(
        prepare_login_from_fresh_account(selected.clone()).unwrap(),
    );
    notified.success_notification = match case {
        Case::AddNoticeDuringLogin => None,
        Case::UpgradeNoticeDuringLogin => Some(runtime_auth_json_switch_notification(selected)),
        Case::NewGenerationDuringLogin
        | Case::ReconcileStaleLogin
        | Case::ReconcileStaleDeferred => {
            notified.generation = Some(coordinator.current_generation());
            Some(RuntimeLoginSuccessNotification::Client(
                RuntimeClientNotification::Warning {
                    message: "obsolete generation notice".into(),
                },
            ))
        }
        _ => Some(RuntimeLoginSuccessNotification::Client(
            RuntimeClientNotification::Warning {
                message: "synthetic switch completed".into(),
            },
        )),
    };
    commands
        .send(RuntimeCommand::LoginPreparedAccount(notified))
        .await
        .unwrap();
    let mut duplicate = RuntimeLoginCommand::fire_and_forget(
        prepare_login_from_fresh_account(selected.clone()).unwrap(),
    );
    if matches!(
        case,
        Case::NewGenerationDuringLogin | Case::ReconcileStaleLogin | Case::ReconcileStaleDeferred
    ) {
        duplicate.generation = Some(coordinator.current_generation());
    }
    assert!(matches!(
        submit_command(&commands, duplicate).await,
        RuntimeLoginResult::Deferred(_)
    ));

    if case == Case::ReconcileStaleDeferred {
        assert_eq!(
            queue_hard_auto_switch(&background, &coordinator, AutoSwitchLoginMode::SwitchedOnly),
            BackgroundAutoSwitchQueueStatus::Queued
        );
        let mut notified = RuntimeLoginCommand::fire_and_forget(
            prepare_login_from_fresh_account(selected.clone()).unwrap(),
        );
        notified.success_notification = Some(runtime_auth_json_switch_notification(selected));
        assert!(matches!(
            submit_command(&commands, notified).await,
            RuntimeLoginResult::Deferred(_)
        ));
    }

    send_json(
        &mut server,
        json!({"method":"thread/status/changed","params":{"threadId":"child",
        "status":{"type":"active","activeFlags":["waitingOnApproval"]}}}),
    )
    .await
    .unwrap();
    receive(&mut tui).await;
    send_json(
        &mut server,
        json!({"method":"turn/completed","params":{"threadId":"root",
        "turn":{"id":"turn","status":"completed"}}}),
    )
    .await
    .unwrap();
    receive(&mut tui).await;
    quiet(&mut server).await;
    // Approval replies still flow while a deferred login waits for a subagent.
    send_json(
        &mut tui,
        json!({"id":"approval","result":{"decision":"accept"}}),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut server).await["id"], "approval");
    // Forced refresh and missing previousAccountId use a local OAuth server in
    // auth_refresh_tests rather than returning the rejected token unchanged.
    send_json(&mut server, json!({"method":"thread/status/changed","params":{"threadId":"child","status":{"type":"idle"}}})).await.unwrap();
    receive(&mut tui).await;

    let query = receive(&mut server).await;
    assert_eq!(query["method"], "thread/loaded/list");
    // A new turn cannot cross either the state-probe or login boundary.
    send_json(
        &mut tui,
        json!({"id":2,"method":"turn/start","params":{"threadId":"root"}}),
    )
    .await
    .unwrap();
    send_json(
        &mut tui,
        json!({"id":3,"method":"turn/interrupt","params":{"threadId":"root","turnId":"turn"}}),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut server).await["id"], 3);
    send_json(&mut server, json!({"id":3,"result":{}}))
        .await
        .unwrap();
    assert_eq!(receive(&mut tui).await["id"], 3);
    send_json(
        &mut server,
        json!({"id":query["id"],"result":{"data":["root","child"],"nextCursor":null}}),
    )
    .await
    .unwrap();
    for thread in ["root", "child"] {
        let query = receive(&mut server).await;
        assert_eq!(query["method"], "thread/read");
        assert_eq!(query["params"]["threadId"], thread);
        send_json(
            &mut server,
            json!({"id":query["id"],"result":{"thread":{"id":thread,"status":{"type":"idle"}}}}),
        )
        .await
        .unwrap();
    }
    let login = receive(&mut server).await;
    assert_eq!(login["method"], "account/login/start");
    assert_eq!(login["params"]["chatgptAccountId"], selected.name);
    quiet(&mut server).await;
    quiet(&mut tui).await; // No success warning before login acknowledgement.
    if matches!(
        case,
        Case::UpgradeNoticeDuringLogin
            | Case::AddNoticeDuringLogin
            | Case::NewGenerationDuringLogin
            | Case::ReconcileStaleLogin
    ) {
        if matches!(
            case,
            Case::NewGenerationDuringLogin | Case::ReconcileStaleLogin
        ) {
            // A hard-limit signal invalidates the generation while its login
            // is still in flight. A fresh intent can select the same snapshot.
            assert_eq!(
                queue_hard_auto_switch(
                    &background,
                    &coordinator,
                    AutoSwitchLoginMode::SwitchedOnly
                ),
                BackgroundAutoSwitchQueueStatus::Queued
            );
        }
        let mut notified = RuntimeLoginCommand::fire_and_forget(
            prepare_login_from_fresh_account(selected.clone()).unwrap(),
        );
        if case == Case::NewGenerationDuringLogin {
            notified.generation = Some(coordinator.current_generation());
        }
        notified.success_notification = Some(
            if matches!(case, Case::AddNoticeDuringLogin | Case::ReconcileStaleLogin) {
                runtime_auth_json_switch_notification(selected)
            } else {
                RuntimeLoginSuccessNotification::Client(RuntimeClientNotification::Warning {
                    message: "synthetic switch completed".into(),
                })
            },
        );
        let (completion, result) = oneshot::channel();
        commands
            .send(RuntimeCommand::LoginPreparedAccount(
                notified.with_completion(completion),
            ))
            .await
            .unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(3), result)
                .await
                .unwrap()
                .unwrap(),
            RuntimeLoginResult::Deferred(_)
        ));
        quiet(&mut tui).await;
    }
    if case == Case::RevertDuringLogin {
        auth_json::write_account_auth(a).unwrap();
        assert!(matches!(
            command(&commands, a).await,
            RuntimeLoginResult::Deferred(_)
        ));
        send_json(&mut server, json!({"id":login["id"],"result":{}}))
            .await
            .unwrap();
        let query = receive(&mut server).await;
        assert_eq!(query["method"], "thread/loaded/list");
        send_json(&mut server, json!({"id":query["id"],"result":{"data":[]}}))
            .await
            .unwrap();
        let login = receive(&mut server).await;
        assert_eq!(login["method"], "account/login/start");
        assert_eq!(login["params"]["chatgptAccountId"], a.name);
        send_json(&mut server, json!({"id":login["id"],"result":{}}))
            .await
            .unwrap();
        assert_eq!(receive(&mut server).await["id"], 2);
        assert_eq!(command(&commands, a).await, RuntimeLoginResult::Success);
        quiet(&mut tui).await; // Superseded login must not announce success.
    } else if case == Case::Reject {
        send_json(
            &mut server,
            json!({"id":login["id"],"error":{"code":-32602,"message":"invalid_request: token rejected"}}),
        )
        .await
        .unwrap();
        assert_eq!(receive(&mut server).await["id"], 2);
        assert!(matches!(
            command(&commands, selected).await,
            RuntimeLoginResult::Terminal(_)
        ));
        quiet(&mut tui).await;
    } else {
        send_json(&mut server, json!({"id":login["id"],"result":{}}))
            .await
            .unwrap();
        let warning = receive(&mut tui).await;
        assert_eq!(warning["method"], "warning");
        if matches!(
            case,
            Case::AddNoticeDuringLogin | Case::ReconcileStaleLogin | Case::ReconcileStaleDeferred
        ) {
            assert!(
                warning["params"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("current auth.json changed")
            );
        } else {
            assert_eq!(warning["params"]["message"], "synthetic switch completed");
        }
        assert_eq!(receive(&mut server).await["id"], 2);
        assert_eq!(
            command(&commands, selected).await,
            RuntimeLoginResult::Success
        );
        quiet(&mut tui).await; // A duplicate intent must not duplicate the warning.
        if case == Case::NoticeAfterLogin {
            let mut notified = RuntimeLoginCommand::fire_and_forget(
                prepare_login_from_fresh_account(selected.clone()).unwrap(),
            );
            notified.success_notification = Some(RuntimeLoginSuccessNotification::Client(
                RuntimeClientNotification::Warning {
                    message: "late detailed reason".into(),
                },
            ));
            commands
                .send(RuntimeCommand::LoginPreparedAccount(notified))
                .await
                .unwrap();
            assert_eq!(
                receive(&mut tui).await["params"]["message"],
                "late detailed reason"
            );
            quiet(&mut server).await; // No redundant login.
        }
    }
    tui.close(None).await.unwrap();
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn runtime_switch_protocol_sequences() {
    if std::env::var_os(CHILD_ENV).is_none() {
        let home = std::env::temp_dir().join(format!("codex-switch-proxy-test-{}", Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::switch_tests::runtime_switch_protocol_sequences",
                "--nocapture",
            ])
            .env(CHILD_ENV, &home)
            .env("HOME", &home)
            .env("CODEX_HOME", home.join(".codex"))
            .env_remove("CODEX_SWITCH_HOME")
            .output()
            .unwrap();
        fs::remove_dir_all(&home).unwrap();
        assert!(
            output.status.success(),
            "isolated proxy test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let home = std::path::PathBuf::from(std::env::var_os(CHILD_ENV).unwrap());
    assert!(home.starts_with(std::env::temp_dir()));
    assert!(
        home.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("codex-switch-proxy-test-")
    );
    assert_eq!(store::config_dir().unwrap(), home.join(".codex-switch"));
    assert_eq!(auth_json::codex_home().unwrap(), home.join(".codex"));
    let a = store::add_account(account("account-a")).unwrap();
    let b = store::add_account(account("account-b")).unwrap();
    let c = store::add_account(account("account-c")).unwrap();
    for case in [
        Case::Success,
        Case::Supersede,
        Case::Reject,
        Case::RevertDuringLogin,
        Case::UpgradeNoticeDuringLogin,
        Case::AddNoticeDuringLogin,
        Case::NoticeAfterLogin,
        Case::NewGenerationDuringLogin,
        Case::ReconcileStaleLogin,
        Case::ReconcileStaleDeferred,
    ] {
        eprintln!("protocol scenario: {case:?}");
        scenario(&a, &b, &c, case).await;
    }
    for replacement in [&a, &c] {
        failed_login_retry_after_reselection(&a, &b, replacement).await;
    }
}

async fn failed_login_retry_after_reselection(
    running: &StoredAccount,
    rejected: &StoredAccount,
    replacement: &StoredAccount,
) {
    auth_json::write_account_auth(running).unwrap();
    let (mut tui, proxy_client) = socket_pair().await;
    let (proxy_server, mut server) = socket_pair().await;
    let (commands, mut command_rx) = mpsc::channel(4);
    let (background, _background_rx) = mpsc::channel(4);
    let (runtime_auth, _) = watch::channel(RuntimeAuthState::new(Instant::now()));
    let mut state = ProxyState::new(
        background,
        shared_runtime_auto_switch_coordinator(),
        runtime_auth,
    );
    let payload = external_auth_payload_from_fresh_account(running.clone()).unwrap();
    state.set_runtime_loaded_auth(runtime_loaded_auth_from_account_and_payload(
        running, &payload,
    ));
    let task = tokio::spawn(async move {
        proxy_websockets(proxy_client, proxy_server, &mut state, &mut command_rx).await
    });
    send_json(&mut tui, json!({"method":"initialized"}))
        .await
        .unwrap();
    assert_eq!(receive(&mut server).await["method"], "initialized");

    auth_json::write_account_auth(rejected).unwrap();
    assert!(matches!(
        command(&commands, rejected).await,
        RuntimeLoginResult::Deferred(_)
    ));
    let query = receive(&mut server).await;
    assert_eq!(query["method"], "thread/loaded/list");
    send_json(&mut server, json!({"id":query["id"],"result":{"data":[]}}))
        .await
        .unwrap();
    let login = receive(&mut server).await;
    assert_eq!(login["method"], "account/login/start");
    send_json(
        &mut server,
        json!({"id":login["id"],"error":{
            "code":-32602,"message":"invalid_request: token rejected"
        }}),
    )
    .await
    .unwrap();
    // A following forwarded frame proves the proxy processed the intercepted
    // failure. Leave that failure unconsumed by the old reconcile attempt.
    send_json(
        &mut server,
        json!({"method":"warning","params":{"message":"barrier"}}),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut tui).await["params"]["message"], "barrier");

    auth_json::write_account_auth(replacement).unwrap();
    let result = command(&commands, replacement).await;
    if replacement.id == running.id {
        assert_eq!(result, RuntimeLoginResult::Success);
    } else {
        assert!(matches!(result, RuntimeLoginResult::Deferred(_)));
    }
    auth_json::write_account_auth(rejected).unwrap();
    assert!(
        matches!(
            command(&commands, rejected).await,
            RuntimeLoginResult::Deferred(_)
        ),
        "reselecting an account must start a new attempt, not replay its old terminal failure"
    );
    let query = receive(&mut server).await;
    assert_eq!(query["method"], "thread/loaded/list");
    send_json(&mut server, json!({"id":query["id"],"result":{"data":[]}}))
        .await
        .unwrap();
    let login = receive(&mut server).await;
    assert_eq!(login["method"], "account/login/start");
    assert_eq!(login["params"]["chatgptAccountId"], rejected.name);
    send_json(&mut server, json!({"id":login["id"],"result":{}}))
        .await
        .unwrap();
    send_json(
        &mut server,
        json!({"method":"warning","params":{"message":"applied"}}),
    )
    .await
    .unwrap();
    assert_eq!(receive(&mut tui).await["params"]["message"], "applied");
    assert_eq!(
        command(&commands, rejected).await,
        RuntimeLoginResult::Success
    );
    tui.close(None).await.unwrap();
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn refresh_without_previous_id_stays_on_runtime_identity() {
    let loaded = RuntimeLoadedAuth {
        chatgpt_user_id: None,
        access_token_fingerprint: [0; 32],
        account_id: "local-running".into(),
        account_label: "running".into(),
        chatgpt_account_id: "running".into(),
        access_token_expires_at: None,
        current_snapshot: None,
    };
    for params in [json!(null), json!({}), json!({"previousAccountId":null})] {
        let mut request =
            json!({"id":1,"method":"account/chatgptAuthTokens/refresh","params":params});
        assert!(pin_refresh_to_runtime_account(&mut request, Some(&loaded)));
        assert_eq!(request["params"]["previousAccountId"], "running");
    }
    let mut request = json!({"params":{"previousAccountId":"explicit"}});
    assert!(pin_refresh_to_runtime_account(&mut request, Some(&loaded)));
    assert_eq!(request["params"]["previousAccountId"], "explicit");
    assert!(!pin_refresh_to_runtime_account(
        &mut json!({"params":{}}),
        None
    ));
}

#[test]
fn disconnect_during_login_forgets_unconfirmed_runtime_identity() {
    let (background, _) = mpsc::channel(1);
    let (auth, _) = watch::channel(RuntimeAuthState::new(Instant::now()));
    let mut state = ProxyState::new(background, shared_runtime_auto_switch_coordinator(), auth);
    state.set_runtime_loaded_auth(RuntimeLoadedAuth {
        chatgpt_user_id: None,
        access_token_fingerprint: [0; 32],
        account_id: "a".into(),
        account_label: "a".into(),
        chatgpt_account_id: "a".into(),
        access_token_expires_at: None,
        current_snapshot: None,
    });
    state.pending_login_account_id = Some("b".into());
    state.clear_connection_pending();
    assert!(state.runtime_auth_state.loaded.is_none());
    assert!(state.app_server_account_id.is_none());
}

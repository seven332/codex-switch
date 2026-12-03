//! The upstream reply deadline is separate from OAuth rotation/persistence.
//! Dropping a callback must not drop credentials already rotated by the issuer.
use super::*;

const REPLY_BUDGET: Duration = Duration::from_secs(8);

pub(super) struct AuthRefresh {
    id: Option<Value>,
    loaded: RuntimeLoadedAuth,
    deadline: Instant,
    pub(super) result: oneshot::Receiver<Result<RefreshedExternalAuth>>,
}

pub(super) fn token_fingerprint(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl ProxyState {
    pub(super) async fn start_auth_refresh<S>(
        &mut self,
        writer: &mut S,
        mut request: Value,
    ) -> Result<()>
    where
        S: Sink<Message> + Unpin,
        S::Error: std::error::Error + Send + Sync + 'static,
    {
        let id = request.get("id").cloned();
        if self.auth_refresh.is_some() {
            return send_error_response(writer, id, "Credential refresh is already in progress")
                .await;
        }
        let loaded = self
            .runtime_auth_state
            .loaded
            .as_ref()
            .filter(|_| self.pending_login_account_id.is_none());
        let valid = loaded.is_some_and(|loaded| {
            pin_refresh_to_runtime_account(&mut request, Some(loaded))
                && request
                    .pointer("/params/previousAccountId")
                    .and_then(Value::as_str)
                    == Some(loaded.chatgpt_account_id.as_str())
                && request.pointer("/params/reason").and_then(Value::as_str) == Some("unauthorized")
        });
        if !valid {
            return send_error_response(
                writer,
                id,
                "Cannot refresh credentials without an unambiguous running account",
            )
            .await;
        }
        let loaded = loaded.expect("validated identity").clone();
        self.turn_gate.cancel_probe();
        let expected = loaded.clone();
        let (tx, result) = oneshot::channel();
        self.auth_refresh = Some(AuthRefresh {
            id,
            loaded,
            deadline: Instant::now() + REPLY_BUDGET,
            result,
        });
        // Intentionally not aborted at the RPC deadline or when this connection closes.
        tokio::spawn(async move {
            let refreshed = refresh_external_auth(&expected).await;
            let _ = tx.send(refreshed);
        });
        Ok(())
    }

    pub(super) fn abandon_auth_refresh_reply(&mut self) {
        if let Some(refresh) = &mut self.auth_refresh {
            refresh.id = None;
        }
    }

    pub(super) async fn expire_auth_refresh<S>(&mut self, writer: &mut S) -> Result<()>
    where
        S: Sink<Message> + Unpin,
        S::Error: std::error::Error + Send + Sync + 'static,
    {
        if let Some(refresh) = &mut self.auth_refresh
            && Instant::now() >= refresh.deadline
            && let Some(id) = refresh.id.take()
        {
            send_error_response(
                writer,
                Some(id),
                "Credential refresh timed out; pending token rotation will still be saved",
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn complete_auth_refresh<S>(
        &mut self,
        writer: &mut S,
        result: std::result::Result<Result<RefreshedExternalAuth>, oneshot::error::RecvError>,
    ) -> Result<()>
    where
        S: Sink<Message> + Unpin,
        S::Error: std::error::Error + Send + Sync + 'static,
    {
        self.expire_auth_refresh(writer).await?;
        let refresh = self.auth_refresh.take().expect("pending refresh");
        let Some(id) = refresh.id else { return Ok(()) };
        if self.pending_login_account_id.is_some()
            || self.runtime_auth_state.loaded.as_ref() != Some(&refresh.loaded)
        {
            return send_error_response(
                writer,
                Some(id),
                "Running account changed during credential refresh",
            )
            .await;
        }
        match result {
            Ok(Ok(refreshed)) => {
                let payload = refreshed.payload;
                let loaded =
                    runtime_loaded_auth_from_account_and_payload(&refreshed.account, &payload);
                send_json(
                    writer,
                    json!({"id":id, "result":{
                        "accessToken":payload.access_token,
                        "chatgptAccountId":payload.chatgpt_account_id,
                        "chatgptPlanType":payload.chatgpt_plan_type
                    }}),
                )
                .await?;
                self.set_runtime_loaded_auth(loaded);
            }
            _ => {
                // Never echo token endpoint response bodies or credential-bearing URLs.
                send_error_response(writer, Some(id), "Failed to refresh running account credentials; reauthentication may be required").await?;
            }
        }
        Ok(())
    }
}

async fn refresh_external_auth(loaded: &RuntimeLoadedAuth) -> Result<RefreshedExternalAuth> {
    // Use the local account ID, not just the workspace shared by multiple users.
    let account = store::get_account_by_selector(&loaded.account_id)?;
    anyhow::ensure!(
        same_identity(&account, loaded),
        "Running account identity changed"
    );
    let account = if token_changed_and_valid(&account, loaded) {
        account
    } else {
        token::refresh_chatgpt_tokens_without_auth_write(&account).await?
    };
    anyhow::ensure!(
        same_identity(&account, loaded) && token_changed_and_valid(&account, loaded),
        "Refresh did not return a new valid credential for the running account"
    );
    let payload = external_auth_payload_from_fresh_account(account.clone())?;
    Ok(RefreshedExternalAuth { account, payload })
}

fn same_identity(account: &StoredAccount, loaded: &RuntimeLoadedAuth) -> bool {
    account.id == loaded.account_id
        && account.chatgpt_user_id == loaded.chatgpt_user_id
        && runtime_chatgpt_account_matches(account, loaded)
}

fn token_changed_and_valid(account: &StoredAccount, loaded: &RuntimeLoadedAuth) -> bool {
    let AuthData::ChatGPT { access_token, .. } = &account.auth_data else {
        return false;
    };
    !access_token.expose_secret().trim().is_empty()
        && token_fingerprint(access_token.expose_secret()) != loaded.access_token_fingerprint
        && token::access_token_expires_at(access_token.expose_secret())
            .is_none_or(|exp| exp > Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::switch_tests::{quiet, receive, socket_pair};

    #[tokio::test]
    async fn old_connection_and_identity_results_never_install_credentials() {
        for disconnected in [false, true] {
            let (background, _rx) = mpsc::channel(1);
            let (runtime, _) = watch::channel(RuntimeAuthState::new(Instant::now()));
            let mut state = ProxyState::new(
                background,
                shared_runtime_auto_switch_coordinator(),
                runtime,
            );
            let loaded = RuntimeLoadedAuth {
                account_id: "a".into(),
                account_label: "a".into(),
                chatgpt_account_id: "a".into(),
                chatgpt_user_id: None,
                access_token_fingerprint: [0; 32],
                access_token_expires_at: None,
                current_snapshot: None,
            };
            state.set_runtime_loaded_auth(loaded.clone());
            let (_tx, result) = oneshot::channel();
            state.auth_refresh = Some(AuthRefresh {
                id: Some(json!("old-refresh")),
                loaded: loaded.clone(),
                deadline: Instant::now() + REPLY_BUDGET,
                result,
            });
            let (mut writer, mut peer) = socket_pair().await;
            if disconnected {
                state.clear_connection_pending();
            } else {
                state.runtime_auth_state.loaded.as_mut().unwrap().account_id = "b".into();
            }
            state
                .complete_auth_refresh(&mut writer, Ok(Err(anyhow::anyhow!("synthetic-secret"))))
                .await
                .unwrap();
            assert!(state.auth_refresh.is_none());
            if disconnected {
                quiet(&mut peer).await;
                assert_eq!(state.runtime_auth_state.loaded, Some(loaded));
            } else {
                let reply = receive(&mut peer).await;
                assert_eq!(reply["id"], "old-refresh");
                assert!(
                    reply["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("account changed")
                );
                assert!(!reply.to_string().contains("synthetic-secret"));
            }
        }
    }
}

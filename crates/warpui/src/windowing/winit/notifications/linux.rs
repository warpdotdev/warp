use std::collections::HashMap;
use std::future::ready;
use std::sync::{Arc, LazyLock, Weak};

use chrono::Utc;
use futures::lock::Mutex;
use futures::{Stream, StreamExt};
use winit::event_loop::EventLoopProxy;
use zbus::{Connection, Message, Proxy, zvariant};

use crate::WindowId;
use crate::notification::{NotificationResponse, NotificationSendError, UserNotification};
use crate::windowing::winit::app::CustomEvent;
use crate::windowing::winit::notifications::NotificationInfo;

const INTERFACE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const DEFAULT_ACTION: &str = "default";

pub(super) async fn send_notification(
    notification_info: NotificationInfo,
    window_id: WindowId,
    proxy: EventLoopProxy<CustomEvent>,
) {
    let NotificationInfo {
        notification_content,
        on_error,
    } = notification_info;

    let event = match show_notification(&notification_content, window_id).await {
        Ok(Some(event)) => event,
        Ok(None) => return,
        Err(err) => {
            let error = NotificationSendError::Other {
                error_message: err.to_string(),
            };
            CustomEvent::UpdateUIApp(Box::new(|ctx| on_error(error, ctx)))
        }
    };
    let _ = proxy.send_event(event);
}

async fn notification_connection() -> zbus::Result<Arc<Connection>> {
    // Plasma can keep notifications actionable in history. Share one D-Bus executor thread
    // across them and release it when the last notification closes.
    static CONNECTION: LazyLock<Mutex<Weak<Connection>>> = LazyLock::new(Mutex::default);
    let mut cached = CONNECTION.lock().await;
    if let Some(connection) = cached.upgrade() {
        return Ok(connection);
    }

    let connection = Arc::new(Connection::session().await?);
    *cached = Arc::downgrade(&connection);
    Ok(connection)
}

async fn show_notification(
    content: &UserNotification,
    window_id: WindowId,
) -> zbus::Result<Option<CustomEvent>> {
    let connection = notification_connection().await?;
    let proxy = Proxy::new(&connection, INTERFACE, PATH, INTERFACE).await?;
    let capabilities: Vec<String> = proxy.call("GetCapabilities", &()).await.unwrap_or_default();

    // notify-rust's action callback omits ActivationToken. Subscribe before Notify on the same
    // connection so even unicast signals arrive in order, and stop if the server restarts.
    let signals = proxy.receive_all_signals().await?;
    let mut owner_changes = proxy.receive_owner_changed().await?;
    let executable = std::env::current_exe()?;
    let app_name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("warp");
    let response =
        NotificationResponse::new(Utc::now().naive_utc(), content.data().map(str::to_owned));
    let reply = proxy
        .call_method(
            "Notify",
            &(
                app_name,
                0u32,
                "",
                content.title(),
                content.body(),
                notification_actions(&capabilities),
                HashMap::<&str, zvariant::Value>::new(),
                -1i32,
            ),
        )
        .await?;
    let id = reply.body().deserialize()?;
    let signals = signals.take_until(owner_changes.next()).filter(|signal| {
        ready(
            signal.recv_position() > reply.recv_position()
                && signal.header().sender() == reply.header().sender(),
        )
    });
    Ok(wait_for_click(id, window_id, response, signals).await)
}

fn notification_actions(capabilities: &[String]) -> &'static [&'static str] {
    if capabilities.iter().any(|cap| cap == "actions") {
        &[DEFAULT_ACTION, "Open"]
    } else {
        &[]
    }
}

async fn wait_for_click(
    id: u32,
    window_id: WindowId,
    response: NotificationResponse,
    mut signals: impl Stream<Item = Message> + Unpin,
) -> Option<CustomEvent> {
    let mut activation_token = None;
    while let Some(signal) = signals.next().await {
        match signal.header().member()?.as_str() {
            "ActivationToken" => {
                if let Ok((notification_id, token)) = signal.body().deserialize::<(u32, String)>()
                    && notification_id == id
                {
                    activation_token = Some(token);
                }
            }
            "ActionInvoked" => {
                if let Ok((notification_id, action)) = signal.body().deserialize::<(u32, &str)>()
                    && notification_id == id
                {
                    if action != DEFAULT_ACTION {
                        activation_token = None;
                        continue;
                    }
                    return Some(CustomEvent::NotificationClicked {
                        window_id,
                        response,
                        activation_token,
                    });
                }
            }
            "NotificationClosed" => {
                if let Ok((notification_id, reason)) = signal.body().deserialize::<(u32, u32)>()
                    && notification_id == id
                {
                    log::info!("Notification closed via {reason}");
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;

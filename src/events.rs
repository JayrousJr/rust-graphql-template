use std::sync::Arc;

use async_graphql::{SimpleObject, Subscription};
use futures_util::Stream;
use serde::Serialize;
use socketioxide::SocketIo;
use socketioxide::extract::{SocketRef, State, TryData};
use socketioxide::handler::ConnectHandler;
use socketioxide::layer::SocketIoLayer;
use tokio::sync::broadcast;

use crate::auth::tokens;
use crate::config::JwtConfig;

/// Socket.IO namespace the NestJS gateway listens on.
pub const NAMESPACE: &str = "/ws";

#[derive(SimpleObject, Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEvent {
    #[graphql(name = "type")]
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub body: Option<String>,
    pub resource_id: Option<String>,
}

/// Real-time delivery: Socket.IO rooms per user, and the GraphQL
/// `onNotification` subscription.
#[derive(Clone)]
pub struct Events {
    io: SocketIo,
    layer: SocketIoLayer,
    feed: broadcast::Sender<NotificationEvent>,
}

#[derive(Debug, serde::Deserialize)]
struct Handshake {
    token: Option<String>,
}

#[derive(Debug)]
struct Unauthorized;

impl std::fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unauthorized")
    }
}

/// The user's room. The token's subject is the user's uniqueId.
pub fn user_room(unique_id: &str) -> String {
    format!("user:{unique_id}")
}

/// Accepts a connection only with a valid access token, from the handshake
/// `auth.token` or an `Authorization: Bearer` header, and joins the user's room.
async fn authenticate(
    socket: SocketRef,
    State(jwt): State<Arc<JwtConfig>>,
    TryData(handshake): TryData<Handshake>,
) -> Result<(), Unauthorized> {
    let header_token = socket
        .req_parts()
        .headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .map(|(_, token)| token.to_owned());
    let token = handshake
        .ok()
        .and_then(|h| h.token)
        .or(header_token)
        .ok_or(Unauthorized)?;
    let claims = tokens::verify(&jwt, &token).map_err(|_| Unauthorized)?;
    socket.join(user_room(&claims.sub));
    socket.extensions.insert(claims.sub);
    Ok(())
}

async fn on_connect(socket: SocketRef) {
    let user = socket.extensions.get::<String>().unwrap_or_default();
    tracing::info!("Client connected: {} (user: {user})", socket.id);
    socket.on_disconnect(async |socket: SocketRef| {
        tracing::info!("Client disconnected: {}", socket.id);
    });
}

impl Events {
    pub fn new(jwt: JwtConfig) -> Self {
        let (layer, io) = SocketIo::builder().with_state(Arc::new(jwt)).build_layer();
        io.ns(NAMESPACE, on_connect.with(authenticate));
        let (feed, _) = broadcast::channel(256);
        Self { io, layer, feed }
    }

    pub fn layer(&self) -> SocketIoLayer {
        self.layer.clone()
    }

    /// Sends `event` to every open socket of the user. Undeliverable events are dropped.
    pub async fn emit_to_user(&self, unique_id: &str, event: &str, data: &impl Serialize) {
        let Some(ns) = self.io.of(NAMESPACE) else {
            return;
        };
        if let Err(err) = ns.to(user_room(unique_id)).emit(event, data).await {
            tracing::debug!(error = %err, "could not deliver {event} to user {unique_id}");
        }
    }

    pub async fn broadcast(&self, event: &str, data: &impl Serialize) {
        if let Some(ns) = self.io.of(NAMESPACE)
            && let Err(err) = ns.emit(event, data).await
        {
            tracing::debug!(error = %err, "could not broadcast {event}");
        }
    }

    /// Publishes to `onNotification` subscribers.
    pub fn publish(&self, event: NotificationEvent) {
        let _ = self.feed.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NotificationEvent> {
        self.feed.subscribe()
    }
}

pub struct EventsSubscription;

#[Subscription(name = "Subscription")]
impl EventsSubscription {
    /// Receive real-time notifications
    async fn on_notification(
        &self,
        ctx: &async_graphql::Context<'_>,
    ) -> impl Stream<Item = NotificationEvent> + use<> {
        let receiver = crate::graphql::CtxExt::state(ctx).events.subscribe();
        futures_util::stream::unfold(receiver, |mut receiver| async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => return Some((event, receiver)),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
    }
}

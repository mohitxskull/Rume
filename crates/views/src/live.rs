//! Live fragments: re-render on events and stream morph patches over SSE.
//!
//! A [`LiveFragment`] owns a stable DOM target id, a room/topic, and an async
//! render function. Fragments are collected in an explicit [`LiveRegistry`]
//! value (never a global) and fed by a [`LiveSource`]. When an event names a
//! registered target, the fragment is re-rendered and an SSE
//! [`PATCH_EVENT`] carrying `{"target", "html", "mode"}` is emitted.
//!
//! The patch HTML is always the fragment's rendered [`Html`]; event data is
//! only ever used to look up a registered target.
//!
//! ```
//! use rume_views::{Html, LiveEvent, LiveFragment, LiveRegistry};
//!
//! # async fn example() {
//! let mut registry = LiveRegistry::new();
//! registry
//!     .try_register(LiveFragment::new("orders", "orders", || async {
//!         Html::raw("<table id=\"orders\"></table>")
//!     }))
//!     .expect("unique target");
//!
//! let patch = registry
//!     .patch_for(&LiveEvent::new("orders"))
//!     .await
//!     .expect("matching target");
//! assert_eq!(patch.target(), "orders");
//! # }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::response::Sse;
use axum::response::sse::{Event, KeepAlive};
use futures_util::Stream;

use crate::component::ViewError;
use crate::html::Html;
use crate::view::View;

/// The SSE event name used for live fragment patches.
pub const PATCH_EVENT: &str = "rume:patch";

/// The client-side DOM update strategy for a patch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PatchMode {
    /// Merge the new markup into the existing node, preserving focus, scroll,
    /// and input state where possible.
    #[default]
    Morph,
}

impl PatchMode {
    /// Returns the wire name of this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Morph => "morph",
        }
    }
}

/// A live DOM patch: update `target` with `html`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    target: String,
    html: Html,
    mode: PatchMode,
}

impl Patch {
    /// Creates a morph patch for `target`.
    pub fn new(target: impl Into<String>, html: Html) -> Self {
        Self {
            target: target.into(),
            html,
            mode: PatchMode::Morph,
        }
    }

    /// Returns the stable target element id.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Returns the rendered fragment markup.
    pub fn html(&self) -> &Html {
        &self.html
    }

    /// Returns the update strategy.
    pub fn mode(&self) -> PatchMode {
        self.mode
    }

    /// Serializes the patch as the JSON payload of a [`PATCH_EVENT`] SSE event.
    ///
    /// HTML is embedded as a JSON string, so it is escaped for the JSON context
    /// on top of the HTML escaping already performed by the view layer.
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "target": self.target,
            "html": self.html.as_str(),
            "mode": self.mode.as_str(),
        })
        .to_string()
    }

    /// Converts the patch into an SSE event.
    pub fn into_sse_event(self) -> Event {
        Event::default().event(PATCH_EVENT).data(self.to_json())
    }
}

/// The boxed future returned by a live fragment render function.
pub type LiveFuture = Pin<Box<dyn Future<Output = Result<Html, ViewError>> + Send + 'static>>;

type RenderFn = Arc<dyn Fn() -> LiveFuture + Send + Sync>;

/// A fragment that can be re-rendered and pushed to clients when an event arrives.
///
/// Fragments are cheap to clone: the render function is shared behind an `Arc`.
pub struct LiveFragment {
    target: String,
    room: String,
    render: RenderFn,
}

impl Clone for LiveFragment {
    fn clone(&self) -> Self {
        Self {
            target: self.target.clone(),
            room: self.room.clone(),
            render: Arc::clone(&self.render),
        }
    }
}

impl fmt::Debug for LiveFragment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveFragment")
            .field("target", &self.target)
            .field("room", &self.room)
            .finish_non_exhaustive()
    }
}

impl LiveFragment {
    /// Creates a live fragment whose render function is infallible.
    pub fn new<F, Fut>(target: impl Into<String>, room: impl Into<String>, render: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Html> + Send + 'static,
    {
        Self::try_new(target, room, move || {
            let future = render();
            async move { Ok(future.await) }
        })
    }

    /// Creates a live fragment whose render function may fail.
    ///
    /// Failures are logged and produce no patch; raw error details never reach
    /// the client.
    pub fn try_new<F, Fut>(target: impl Into<String>, room: impl Into<String>, render: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Html, ViewError>> + Send + 'static,
    {
        Self {
            target: target.into(),
            room: room.into(),
            render: Arc::new(move || Box::pin(render())),
        }
    }

    /// Returns the stable target element id.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Returns the room or topic this fragment listens to.
    pub fn room(&self) -> &str {
        &self.room
    }

    /// Renders the fragment's current markup.
    pub async fn render(&self) -> Result<Html, ViewError> {
        (self.render)().await
    }
}

/// An incoming event that asks for one target to be re-rendered.
///
/// Only the target is carried across the [`LiveSource`] seam: fragment render
/// functions read their own server-side state, so event payloads are never
/// interpolated into patches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEvent {
    target: String,
}

impl LiveEvent {
    /// Creates an event for `target`.
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
        }
    }

    /// Returns the requested target id.
    pub fn target(&self) -> &str {
        &self.target
    }
}

/// Errors raised when registering live fragments.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LiveError {
    /// The target id was empty.
    #[error("live fragment target must not be empty")]
    EmptyTarget,
    /// The target id contained characters outside `[A-Za-z0-9_-]`.
    #[error("live fragment target `{0}` contains unsupported characters")]
    InvalidTarget(String),
    /// The room/topic was empty.
    #[error("live fragment room must not be empty")]
    EmptyRoom,
    /// Another fragment already owns the target id.
    #[error("duplicate live fragment target: {0}")]
    DuplicateTarget(String),
}

/// An explicit registry of live fragments keyed by target id.
///
/// The registry is a value: the application creates it, passes it to
/// [`View::live`] while rendering, and hands it to [`live_sse`] for patch
/// delivery. There is no global registry.
#[derive(Clone, Debug, Default)]
pub struct LiveRegistry {
    fragments: BTreeMap<String, LiveFragment>,
}

impl LiveRegistry {
    /// Creates an empty registry.
    ///
    /// ```
    /// use rume_views::LiveRegistry;
    ///
    /// let registry = LiveRegistry::new();
    /// assert!(registry.rooms().is_empty());
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts `fragment`, returning any fragment previously registered for the
    /// same target.
    ///
    /// Validates the target id and room first: an invalid fragment is never
    /// stored, even through the raw insertion path.
    pub fn insert(&mut self, fragment: LiveFragment) -> Result<Option<LiveFragment>, LiveError> {
        validate_target(fragment.target())?;
        if fragment.room().is_empty() {
            return Err(LiveError::EmptyRoom);
        }
        Ok(self.fragments.insert(fragment.target.clone(), fragment))
    }

    /// Registers `fragment`, rejecting duplicate targets and invalid ids.
    pub fn try_register(&mut self, fragment: LiveFragment) -> Result<(), LiveError> {
        validate_target(fragment.target())?;
        if fragment.room().is_empty() {
            return Err(LiveError::EmptyRoom);
        }
        if self.fragments.contains_key(fragment.target()) {
            return Err(LiveError::DuplicateTarget(fragment.target().to_string()));
        }
        self.fragments.insert(fragment.target.clone(), fragment);
        Ok(())
    }

    /// Builder form of [`LiveRegistry::try_register`].
    pub fn with(mut self, fragment: LiveFragment) -> Result<Self, LiveError> {
        self.try_register(fragment)?;
        Ok(self)
    }

    /// Returns the fragment registered for `target`.
    pub fn get(&self, target: &str) -> Option<&LiveFragment> {
        self.fragments.get(target)
    }

    /// Removes and returns the fragment registered for `target`.
    pub fn remove(&mut self, target: &str) -> Option<LiveFragment> {
        self.fragments.remove(target)
    }

    /// Returns the number of registered fragments.
    pub fn len(&self) -> usize {
        self.fragments.len()
    }

    /// Returns `true` when no fragments are registered.
    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    /// Iterates over registered fragments.
    pub fn fragments(&self) -> impl Iterator<Item = &LiveFragment> {
        self.fragments.values()
    }

    /// Iterates over registered target ids.
    pub fn targets(&self) -> impl Iterator<Item = &str> {
        self.fragments.keys().map(String::as_str)
    }

    /// Returns the distinct rooms used by registered fragments.
    pub fn rooms(&self) -> BTreeSet<&str> {
        self.fragments.values().map(LiveFragment::room).collect()
    }

    /// Re-renders the fragment matching `event` and returns its patch.
    ///
    /// Unknown targets are ignored. The patch target always comes from the
    /// registered fragment, never from the event.
    pub async fn patch_for(&self, event: &LiveEvent) -> Option<Patch> {
        let fragment = self.fragments.get(event.target())?;
        match fragment.render().await {
            Ok(html) => Some(Patch::new(fragment.target(), html)),
            Err(error) => {
                tracing::error!(
                    %error,
                    target = fragment.target(),
                    "live fragment failed to render"
                );
                None
            }
        }
    }
}

fn validate_target(target: &str) -> Result<(), LiveError> {
    if target.is_empty() {
        return Err(LiveError::EmptyTarget);
    }
    if !target
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(LiveError::InvalidTarget(target.to_string()));
    }
    Ok(())
}

/// The future returned by [`LiveSource::recv`].
pub type LiveRecvFuture<'a> = Pin<Box<dyn Future<Output = Option<LiveEvent>> + Send + 'a>>;

/// A seam for incoming live events.
///
/// Implementations can be backed by an in-memory channel (for tests and
/// single-process apps), a `RealtimeHub` subscription, or any other transport.
pub trait LiveSource: Send {
    /// Receives the next event, or `None` when the source is closed.
    fn recv(&mut self) -> LiveRecvFuture<'_>;
}

/// The sending half of an in-memory [`LiveSource`].
#[derive(Clone, Debug)]
pub struct MemoryLiveSender {
    tx: tokio::sync::broadcast::Sender<LiveEvent>,
}

/// An in-memory [`LiveSource`] backed by a Tokio broadcast channel.
#[derive(Debug)]
pub struct MemoryLiveSource {
    rx: tokio::sync::broadcast::Receiver<LiveEvent>,
}

impl MemoryLiveSource {
    /// Creates a connected sender/source pair.
    pub fn channel(capacity: usize) -> (MemoryLiveSender, MemoryLiveSource) {
        let (tx, rx) = tokio::sync::broadcast::channel(capacity.max(1));
        (MemoryLiveSender { tx }, MemoryLiveSource { rx })
    }
}

impl MemoryLiveSender {
    /// Publishes `event`, returning the number of active sources.
    pub fn send(&self, event: LiveEvent) -> usize {
        self.tx.send(event).unwrap_or(0)
    }

    /// Creates another source subscribed to this sender.
    pub fn subscribe(&self) -> MemoryLiveSource {
        MemoryLiveSource {
            rx: self.tx.subscribe(),
        }
    }
}

impl LiveSource for MemoryLiveSource {
    fn recv(&mut self) -> LiveRecvFuture<'_> {
        Box::pin(async move {
            loop {
                match self.rx.recv().await {
                    Ok(event) => return Some(event),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "live source lagged; skipping events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
    }
}

/// Builds an SSE response that streams [`PATCH_EVENT`] events for `registry`.
///
/// The stream ends when `source` closes, and axum drops it when the client
/// disconnects. Unknown targets are ignored.
pub fn live_sse<S>(
    registry: LiveRegistry,
    source: S,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>>
where
    S: LiveSource + 'static,
{
    let stream =
        futures_util::stream::unfold((registry, source), |(registry, mut source)| async move {
            loop {
                let event = source.recv().await?;
                if let Some(patch) = registry.patch_for(&event).await {
                    return Some((
                        Ok::<_, Infallible>(patch.into_sse_event()),
                        (registry, source),
                    ));
                }
            }
        });
    Sse::new(stream).keep_alive(KeepAlive::new())
}

impl View {
    /// Embeds `fragment`'s current HTML and registers it for live patches.
    ///
    /// Returns [`LiveError::DuplicateTarget`] when another fragment already
    /// owns the same target id.
    pub async fn live(
        self,
        registry: &mut LiveRegistry,
        fragment: LiveFragment,
    ) -> Result<Self, LiveError> {
        let html = match fragment.render().await {
            Ok(html) => html,
            Err(error) => {
                tracing::error!(
                    %error,
                    target = fragment.target(),
                    "live fragment failed to render; embedding empty markup"
                );
                Html::empty()
            }
        };
        registry.try_register(fragment)?;
        Ok(self.body(html))
    }
}

#[cfg(feature = "live")]
pub use realtime_source::RealtimeLiveSource;

#[cfg(feature = "live")]
mod realtime_source {
    use std::fmt;

    use rume_realtime::realtime::hub::RealtimeSubscription;
    use rume_realtime::realtime::{RealtimeError, RealtimeEvent, RealtimeHub, RealtimeRecv};

    use super::{LiveEvent, LiveRecvFuture, LiveRegistry, LiveSource};

    /// A [`LiveSource`] backed by [`RealtimeHub`] room subscriptions.
    ///
    /// Events are mapped to targets by their JSON `target` field:
    /// `RealtimeEvent::new("orders.changed", json!({"target": "orders"}))`.
    /// Events without a string `target` are ignored. The event payload is never
    /// rendered into a patch.
    pub struct RealtimeLiveSource {
        subscriptions: Vec<RealtimeSubscription>,
    }

    impl RealtimeLiveSource {
        /// Subscribes to every room used by `registry` for `tenant`.
        pub async fn for_registry(
            hub: &RealtimeHub,
            tenant: &str,
            registry: &LiveRegistry,
        ) -> Result<Self, RealtimeError> {
            let rooms = registry.rooms();
            let mut subscriptions = Vec::with_capacity(rooms.len());
            for room in rooms {
                subscriptions.push(hub.subscribe(tenant, room).await?);
            }
            Ok(Self { subscriptions })
        }
    }

    impl fmt::Debug for RealtimeLiveSource {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RealtimeLiveSource")
                .field("subscriptions", &self.subscriptions.len())
                .finish()
        }
    }

    impl LiveSource for RealtimeLiveSource {
        fn recv(&mut self) -> LiveRecvFuture<'_> {
            Box::pin(async move {
                loop {
                    if self.subscriptions.is_empty() {
                        return None;
                    }
                    let futures: Vec<_> = self
                        .subscriptions
                        .iter_mut()
                        .map(|subscription| Box::pin(subscription.recv()))
                        .collect();
                    let (received, index, remaining) =
                        futures_util::future::select_all(futures).await;
                    drop(remaining);
                    match received {
                        RealtimeRecv::Event(event) => {
                            if let Some(target) = event_target(&event) {
                                return Some(LiveEvent::new(target));
                            }
                        }
                        RealtimeRecv::Lagged(skipped) => {
                            tracing::warn!(skipped, "realtime live source lagged");
                        }
                        RealtimeRecv::Shutdown | RealtimeRecv::Closed => {
                            self.subscriptions.remove(index);
                        }
                    }
                }
            })
        }
    }

    fn event_target(event: &RealtimeEvent) -> Option<&str> {
        event.data.get("target").and_then(serde_json::Value::as_str)
    }
}

/// A minimal client runtime that subscribes to the live SSE endpoint and
/// applies [`PATCH_EVENT`] patches with an id-preserving morph.
///
/// Include it as a script and point it at the endpoint:
///
/// ```html
/// <script src="/assets/rume-live.js" data-rume-live="/sse/orders"></script>
/// ```
///
/// It exposes `window.rumeLive = { connect, morph, apply }` for manual wiring.
/// There is no build step: the runtime is plain JavaScript.
pub const LIVE_CLIENT_JS: &str = r#"(() => {
  "use strict";

  function morph(from, to) {
    if (from.nodeType !== to.nodeType || from.nodeName !== to.nodeName) {
      const replacement = to.cloneNode(true);
      from.replaceWith(replacement);
      return replacement;
    }
    if (from.nodeType === Node.TEXT_NODE || from.nodeType === Node.COMMENT_NODE) {
      if (from.nodeValue !== to.nodeValue) from.nodeValue = to.nodeValue;
      return from;
    }
    if (from.nodeType === Node.ELEMENT_NODE) {
      for (const attr of Array.from(from.attributes)) {
        if (!to.hasAttribute(attr.name)) from.removeAttribute(attr.name);
      }
      for (const attr of Array.from(to.attributes)) {
        if (from.getAttribute(attr.name) !== attr.value) {
          from.setAttribute(attr.name, attr.value);
        }
      }
    }
    const have = Array.from(from.childNodes);
    const want = Array.from(to.childNodes);
    const keyed = new Map();
    for (const child of have) if (child.id) keyed.set(child.id, child);
    const keep = new Set();
    want.forEach((next, index) => {
      let match = (next.id && keyed.get(next.id)) || have[index];
      if (match && keep.has(match)) match = null;
      if (!match) {
        match = next.cloneNode(true);
        from.appendChild(match);
      } else {
        match = morph(match, next);
      }
      keep.add(match);
      if (next.id) keyed.delete(next.id);
      if (from.childNodes[index] !== match) {
        from.insertBefore(match, from.childNodes[index] || null);
      }
    });
    for (const child of Array.from(from.childNodes)) {
      if (!keep.has(child)) child.remove();
    }
    return from;
  }

  function apply(patch) {
    const target = document.getElementById(patch.target);
    if (!target) return;
    const template = document.createElement("template");
    template.innerHTML = patch.html;
    const next = template.content.firstElementChild;
    if (!next) return;
    if (patch.mode === "morph") morph(target, next);
    else target.replaceWith(next);
  }

  function connect(endpoint) {
    const source = new EventSource(endpoint, { withCredentials: true });
    source.addEventListener("rume:patch", (message) => {
      let patch;
      try {
        patch = JSON.parse(message.data);
      } catch (_) {
        return;
      }
      if (patch && typeof patch.target === "string") apply(patch);
    });
    return source;
  }

  window.rumeLive = { connect, morph, apply };
  const script = document.currentScript;
  const endpoint = script && script.dataset ? script.dataset.rumeLive : null;
  if (endpoint) connect(endpoint);
})();
"#;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::to_bytes;
    use axum::response::IntoResponse;
    use serde_json::Value;

    use super::{
        LIVE_CLIENT_JS, LiveError, LiveEvent, LiveFragment, LiveRegistry, LiveSource,
        MemoryLiveSource, PATCH_EVENT, PatchMode, live_sse,
    };
    use crate::html::Html;
    use crate::view::View;

    fn counting_fragment(
        target: &'static str,
        room: &'static str,
        renders: Arc<AtomicUsize>,
    ) -> LiveFragment {
        LiveFragment::new(target, room, move || {
            let renders = Arc::clone(&renders);
            async move {
                let count = renders.fetch_add(1, Ordering::SeqCst) + 1;
                Html::raw(format!(
                    "<section id=\"{target}\" data-renders=\"{count}\">v{count}</section>"
                ))
            }
        })
    }

    fn registry_with(targets: &[(&'static str, Arc<AtomicUsize>)]) -> LiveRegistry {
        let mut registry = LiveRegistry::new();
        for (target, renders) in targets {
            registry
                .try_register(counting_fragment(target, "room", Arc::clone(renders)))
                .expect("unique target");
        }
        registry
    }

    #[tokio::test]
    async fn event_rerenders_only_the_matching_target() {
        let orders = Arc::new(AtomicUsize::new(0));
        let users = Arc::new(AtomicUsize::new(0));
        let registry = registry_with(&[
            ("orders", Arc::clone(&orders)),
            ("users", Arc::clone(&users)),
        ]);

        let patch = registry
            .patch_for(&LiveEvent::new("orders"))
            .await
            .expect("matching fragment");

        assert_eq!(patch.target(), "orders");
        assert_eq!(orders.load(Ordering::SeqCst), 1);
        assert_eq!(users.load(Ordering::SeqCst), 0);
        assert!(patch.html().as_str().contains("id=\"orders\""));
        assert!(!patch.html().as_str().contains("id=\"users\""));
    }

    #[tokio::test]
    async fn patch_json_escapes_rendered_html() {
        let mut registry = LiveRegistry::new();
        registry
            .try_register(LiveFragment::new("card", "room", || async {
                Html::raw(r#"<p title="a&b">O'Brien &amp; <b>hi</b></p>"#)
            }))
            .expect("register");

        let patch = registry
            .patch_for(&LiveEvent::new("card"))
            .await
            .expect("patch");
        assert_eq!(patch.mode(), PatchMode::Morph);

        let json = patch.to_json();
        assert!(
            json.contains(r#"\"a&b\""#),
            "quotes from the HTML must be JSON-escaped: {json}"
        );

        let value: Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["target"], "card");
        assert_eq!(value["mode"], "morph");
        assert_eq!(
            value["html"],
            r#"<p title="a&b">O'Brien &amp; <b>hi</b></p>"#
        );
    }

    #[tokio::test]
    async fn unknown_target_is_ignored_without_rendering() {
        let renders = Arc::new(AtomicUsize::new(0));
        let registry = registry_with(&[("orders", Arc::clone(&renders))]);

        let patch = registry
            .patch_for(&LiveEvent::new("<script>alert(1)</script>"))
            .await;

        assert!(patch.is_none());
        assert_eq!(
            renders.load(Ordering::SeqCst),
            0,
            "unknown targets must not re-render registered fragments"
        );
    }

    #[tokio::test]
    async fn sse_stream_yields_patch_and_ends_when_source_closes() {
        let renders = Arc::new(AtomicUsize::new(0));
        let registry = registry_with(&[("orders", Arc::clone(&renders))]);
        let (sender, source) = MemoryLiveSource::channel(8);

        sender.send(LiveEvent::new("orders"));
        // Close the source so the SSE stream terminates after the event.
        drop(sender);

        let response = live_sse(registry, source).into_response();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("stream must end when the source closes");
        let body = String::from_utf8_lossy(&body);

        assert!(body.contains(&format!("event: {PATCH_EVENT}")), "{body}");
        let data = body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("patch data line");
        let value: Value = serde_json::from_str(data).expect("patch JSON");
        assert_eq!(value["target"], "orders");
        assert_eq!(value["mode"], "morph");
        assert!(value["html"].as_str().unwrap().contains("id=\"orders\""));
        assert_eq!(renders.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sse_stream_skips_unknown_targets_and_keeps_streaming() {
        let renders = Arc::new(AtomicUsize::new(0));
        let registry = registry_with(&[("orders", Arc::clone(&renders))]);
        let (sender, source) = MemoryLiveSource::channel(8);

        sender.send(LiveEvent::new("missing"));
        sender.send(LiveEvent::new("orders"));
        // Close the source so the SSE stream terminates after the two events.
        drop(sender);

        let response = live_sse(registry, source).into_response();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("stream end");
        let body = String::from_utf8_lossy(&body);

        assert_eq!(body.matches(&format!("event: {PATCH_EVENT}")).count(), 1);
        assert!(body.contains("\"target\":\"orders\""));
        assert!(!body.contains("missing"));
    }

    #[tokio::test]
    async fn multiple_fragments_preserve_their_own_targets() {
        let orders = Arc::new(AtomicUsize::new(0));
        let users = Arc::new(AtomicUsize::new(0));
        let registry = registry_with(&[
            ("orders", Arc::clone(&orders)),
            ("users", Arc::clone(&users)),
        ]);

        let first = registry
            .patch_for(&LiveEvent::new("users"))
            .await
            .expect("users patch");
        let second = registry
            .patch_for(&LiveEvent::new("orders"))
            .await
            .expect("orders patch");

        assert_eq!(first.target(), "users");
        assert!(first.html().as_str().contains("id=\"users\""));
        assert_eq!(second.target(), "orders");
        assert!(second.html().as_str().contains("id=\"orders\""));
        assert_eq!(orders.load(Ordering::SeqCst), 1);
        assert_eq!(users.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn view_live_embeds_current_html_and_registers_the_fragment() {
        let renders = Arc::new(AtomicUsize::new(0));
        let fragment = counting_fragment("orders", "orders", Arc::clone(&renders));
        let mut registry = LiveRegistry::new();

        let view = View::page("Orders")
            .live(&mut registry, fragment)
            .await
            .expect("register");
        let rendered = view.render(&crate::ViewContext::new());

        assert!(rendered.as_str().contains("id=\"orders\""));
        assert!(rendered.as_str().contains("data-renders=\"1\""));
        assert!(registry.get("orders").is_some());

        let patch = registry
            .patch_for(&LiveEvent::new("orders"))
            .await
            .expect("patch");
        assert!(patch.html().as_str().contains("data-renders=\"2\""));
    }

    #[tokio::test]
    async fn registry_rejects_duplicate_and_invalid_targets() {
        let mut registry = LiveRegistry::new();
        registry
            .try_register(LiveFragment::new("orders", "orders", || async {
                Html::empty()
            }))
            .expect("first");

        let duplicate = registry
            .try_register(LiveFragment::new("orders", "orders", || async {
                Html::empty()
            }))
            .expect_err("duplicate target");
        assert_eq!(duplicate, LiveError::DuplicateTarget("orders".to_string()));

        let invalid = registry
            .try_register(LiveFragment::new("bad target", "orders", || async {
                Html::empty()
            }))
            .expect_err("invalid target");
        assert_eq!(invalid, LiveError::InvalidTarget("bad target".to_string()));

        // The raw insertion path validates too: nothing invalid is ever stored.
        assert_eq!(
            registry
                .insert(LiveFragment::new("bad target", "orders", || async {
                    Html::empty()
                }))
                .expect_err("invalid target"),
            LiveError::InvalidTarget("bad target".to_string())
        );
        assert_eq!(
            registry
                .insert(LiveFragment::new("live", "", || async { Html::empty() }))
                .expect_err("empty room"),
            LiveError::EmptyRoom
        );
        assert!(registry.get("bad target").is_none());
        assert!(registry.get("live").is_none());
    }

    #[test]
    fn memory_source_receives_every_sent_event() {
        let (sender, mut source) = MemoryLiveSource::channel(4);
        sender.send(LiveEvent::new("a"));
        sender.send(LiveEvent::new("b"));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            assert_eq!(source.recv().await, Some(LiveEvent::new("a")));
            assert_eq!(source.recv().await, Some(LiveEvent::new("b")));
            drop(sender);
            assert_eq!(source.recv().await, None);
        });
    }

    #[test]
    fn client_js_subscribes_and_applies_patches() {
        assert!(LIVE_CLIENT_JS.contains("new EventSource(endpoint"));
        assert!(LIVE_CLIENT_JS.contains("addEventListener(\"rume:patch\""));
        assert!(LIVE_CLIENT_JS.contains("JSON.parse(message.data)"));
        assert!(LIVE_CLIENT_JS.contains("document.getElementById(patch.target)"));
        assert!(LIVE_CLIENT_JS.contains("function morph("));
        assert!(LIVE_CLIENT_JS.contains("window.rumeLive"));
        assert!(LIVE_CLIENT_JS.contains("script.dataset.rumeLive"));
    }

    #[cfg(feature = "live")]
    #[tokio::test]
    async fn realtime_source_maps_target_field_and_ignores_other_events() {
        use rume_realtime::realtime::{RealtimeConfig, RealtimeEvent, RealtimeHub};

        let hub = RealtimeHub::new(RealtimeConfig::default());
        let mut registry = LiveRegistry::new();
        registry
            .try_register(LiveFragment::new("orders", "orders", || async {
                Html::empty()
            }))
            .expect("register");

        let mut source = super::RealtimeLiveSource::for_registry(&hub, "tenant-a", &registry)
            .await
            .expect("subscribe");

        hub.publish(
            "tenant-a",
            "orders",
            RealtimeEvent::new("noise", serde_json::json!({"ignored": true})),
        )
        .await
        .expect("publish noise");
        hub.publish(
            "tenant-a",
            "orders",
            RealtimeEvent::new("orders.changed", serde_json::json!({"target": "orders"})),
        )
        .await
        .expect("publish target");

        assert_eq!(source.recv().await, Some(LiveEvent::new("orders")));
    }
}

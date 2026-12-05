//! Cross-device browser automation routing and mobile/remote backend bridge.
//!
//! Decouples workflow orchestration from the concrete browser runtime so the exact same
//! `bot_browser::script_app::AutomationScriptApp` can run:
//! - Locally on Desktop (CEF 156 / CDP)
//! - On a paired Desktop / self-hosted daemon (`RemoteDesktop`) for background/mobile triggers
//! - Locally inside a mobile foreground `WKWebView` / Android `WebView` (`MobileWebView`)
//! - Or via zero-browser `HttpDistilled` fallback in mobile background tasks.

use std::collections::BTreeMap;

use async_trait::async_trait;
use bot_browser::script_app::AutomationScriptApp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflows::model::{BrowserExecutionTarget, TakeoverRequest};

/// Runtime surface where a workflow run is currently being orchestrated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionSurface {
    #[default]
    Desktop,
    ServerHeadless,
    MobileForeground,
    MobileBackground,
}

/// Concrete browser route selected by [`select_browser_route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedBrowserRoute {
    DesktopLocal,
    RemoteDesktop,
    MobileWebView,
    HttpDistilled,
}

/// Errors raised when no compatible browser route exists for the current surface.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BrowserRouteError {
    #[error(
        "mobile background execution cannot run an interactive WebView; pair a remote desktop/daemon or enable an HTTP-distilled fallback"
    )]
    MobileBackgroundRequiresRemoteOrHttp,
    #[error("requested route `{requested:?}` is incompatible with surface `{surface:?}`")]
    IncompatibleRoute {
        requested: BrowserExecutionTarget,
        surface: ExecutionSurface,
    },
}

/// Selects the optimal zero-token browser backend for the given execution surface.
///
/// Key mobile invariants:
/// - `MobileBackground` NEVER attempts to launch a local WebView (iOS suspends WKWebView in ~30s
///   and Android Doze throttles it); it routes to `HttpDistilled` (if available) or `RemoteDesktop`.
/// - `MobileForeground` prefers `MobileWebView` when `Auto`, preserving local IP/session state
///   and enabling instant foreground CAPTCHA/login takeover.
pub fn select_browser_route(
    requested: BrowserExecutionTarget,
    surface: ExecutionSurface,
    has_http_fallback: bool,
    has_remote_daemon: bool,
) -> Result<ResolvedBrowserRoute, BrowserRouteError> {
    match requested {
        BrowserExecutionTarget::HttpDistilled => Ok(ResolvedBrowserRoute::HttpDistilled),
        BrowserExecutionTarget::RemoteDesktop => Ok(ResolvedBrowserRoute::RemoteDesktop),
        BrowserExecutionTarget::DesktopLocal => match surface {
            ExecutionSurface::Desktop | ExecutionSurface::ServerHeadless => {
                Ok(ResolvedBrowserRoute::DesktopLocal)
            }
            _ => Err(BrowserRouteError::IncompatibleRoute { requested, surface }),
        },
        BrowserExecutionTarget::MobileWebView => match surface {
            ExecutionSurface::MobileForeground => Ok(ResolvedBrowserRoute::MobileWebView),
            ExecutionSurface::MobileBackground => {
                Err(BrowserRouteError::MobileBackgroundRequiresRemoteOrHttp)
            }
            _ => Err(BrowserRouteError::IncompatibleRoute { requested, surface }),
        },
        BrowserExecutionTarget::Auto => match surface {
            ExecutionSurface::Desktop | ExecutionSurface::ServerHeadless => {
                Ok(ResolvedBrowserRoute::DesktopLocal)
            }
            ExecutionSurface::MobileForeground => Ok(ResolvedBrowserRoute::MobileWebView),
            ExecutionSurface::MobileBackground => {
                if has_http_fallback {
                    Ok(ResolvedBrowserRoute::HttpDistilled)
                } else if has_remote_daemon {
                    Ok(ResolvedBrowserRoute::RemoteDesktop)
                } else {
                    Err(BrowserRouteError::MobileBackgroundRequiresRemoteOrHttp)
                }
            }
        },
    }
}

/// Outcome returned by [`WorkflowBrowserBackend::run_script`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BrowserRunOutcome {
    /// Script completed deterministically with zero LLM tokens.
    Completed {
        route: ResolvedBrowserRoute,
        extracted: Value,
    },
    /// Script hit a `HumanCheckpoint` (login, payment, or CAPTCHA) and paused cleanly
    /// for interactive takeover on Desktop or Mobile/Telegram.
    HumanCheckpointRequired(TakeoverRequest),
}

/// Pluggable browser execution backend bridging `DurableWorkflowEngine` to
/// CEF 156 / CDP, `fabushi_remote_engine`, or a mobile `WKWebView` / Android `WebView` adapter.
#[async_trait]
pub trait WorkflowBrowserBackend: Send + Sync {
    async fn run_script(
        &self,
        run_id: &str,
        node_id: &str,
        route: ResolvedBrowserRoute,
        app: &AutomationScriptApp,
        params: &BTreeMap<String, String>,
    ) -> Result<BrowserRunOutcome, String>;
}

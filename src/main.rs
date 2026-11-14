use base64::{Engine as _, engine::general_purpose};
use clap::{ArgAction, CommandFactory, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::io::{self, IsTerminal, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, oneshot};
use url::Url;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

const ASK_BRIDGE_CHROME_MARKER: &str = "--ask-bridge-instance";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginState {
    LoggedIn,
    LoggedOut,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct LoginSignals {
    account: bool,
    auth_control: bool,
    auth_path: bool,
    composer: bool,
    stable: bool,
}

impl LoginSignals {
    fn state(self, provider: Provider) -> LoginState {
        if self.auth_path {
            LoginState::LoggedOut
        } else if provider == Provider::Grok && self.auth_control {
            LoginState::LoggedOut
        } else if self.account {
            LoginState::LoggedIn
        } else if !self.stable {
            LoginState::Unknown
        } else if self.auth_control {
            LoginState::LoggedOut
        } else if self.composer && matches!(provider, Provider::ChatGpt | Provider::Grok) {
            LoginState::LoggedIn
        } else {
            LoginState::Unknown
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Provider {
    #[value(name = "chatgpt")]
    ChatGpt,
    #[value(name = "gemini")]
    Gemini,
    #[value(name = "claude")]
    Claude,
    #[value(name = "grok")]
    Grok,
}

impl Provider {
    fn from_config_value(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "chatgpt" | "chat-gpt" | "chat_gpt" => Some(Provider::ChatGpt),
            "gemini" => Some(Provider::Gemini),
            "claude" | "claude-ai" | "claude_ai" | "claudeai" => Some(Provider::Claude),
            "grok" => Some(Provider::Grok),
            _ => None,
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Provider::ChatGpt => "ChatGPT",
            Provider::Gemini => "Gemini",
            Provider::Claude => "Claude",
            Provider::Grok => "Grok",
        }
    }

    fn home_url(self) -> &'static str {
        match self {
            Provider::ChatGpt => "https://chatgpt.com/",
            Provider::Gemini => "https://gemini.google.com/app",
            Provider::Claude => "https://claude.ai/new",
            Provider::Grok => "https://grok.com/",
        }
    }

    /// URL used to open a fresh temporary chat. ChatGPT accepts the
    /// `temporary-chat=true` query parameter; Gemini and Claude have no URL
    /// switch, so they start from the normal new-chat page and the temporary
    /// mode is enabled through the page UI instead (see
    /// `ensure_temporary_chat`).
    fn temporary_start_url(self) -> &'static str {
        match self {
            Provider::ChatGpt => "https://chatgpt.com/?temporary-chat=true",
            Provider::Gemini => "https://gemini.google.com/app",
            Provider::Claude => "https://claude.ai/new",
            // Grok has no temporary mode. `--temporary` is rejected before this
            // URL is used; the arm exists so the provider match stays exhaustive.
            Provider::Grok => "https://grok.com/",
        }
    }

    /// The provider's own name for its temporary mode.
    fn temporary_mode_name(self) -> &'static str {
        match self {
            Provider::ChatGpt | Provider::Gemini => "Temporary chat",
            Provider::Claude => "Incognito chat",
            Provider::Grok => "Temporary chat",
        }
    }

    fn owns_url(self, url: &str) -> bool {
        Self::from_url(url) == Some(self)
    }

    fn from_url(url: &str) -> Option<Self> {
        let parsed = Url::parse(url).ok()?;
        if parsed.scheme() != "https" {
            return None;
        }

        match parsed.host_str()?.to_ascii_lowercase().as_str() {
            "chatgpt.com" | "www.chatgpt.com" => Some(Provider::ChatGpt),
            "gemini.google.com" => Some(Provider::Gemini),
            "claude.ai" | "www.claude.ai" => Some(Provider::Claude),
            "grok.com" | "www.grok.com" => Some(Provider::Grok),
            _ => None,
        }
    }

    fn conversation_url_from_id(self, session_id: &str) -> String {
        match self {
            Provider::ChatGpt => format!("https://chatgpt.com/c/{session_id}"),
            Provider::Gemini => format!("https://gemini.google.com/app/{session_id}"),
            Provider::Claude => format!("https://claude.ai/chat/{session_id}"),
            Provider::Grok => format!("https://grok.com/c/{session_id}"),
        }
    }

    fn owns_conversation_url(self, url: &Url) -> bool {
        if Self::from_url(url.as_str()) != Some(self) {
            return false;
        }

        let path_segments: Vec<&str> = url
            .path_segments()
            .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
            .unwrap_or_default();
        let marker = match self {
            Provider::ChatGpt => "c",
            Provider::Gemini => "app",
            Provider::Claude => "chat",
            Provider::Grok => "c",
        };

        path_segments
            .windows(2)
            .any(|segments| segments[0] == marker && !segments[1].is_empty())
    }

    fn ready_check_js(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r#"() => {
                    const hasAuthButton = Array.from(document.querySelectorAll('a, button'))
                        .some((el) => el.getClientRects().length > 0 &&
                            /^(log in|login|sign in|sign up|登入|登錄|登录|註冊|注册|免費註冊)$/i.test((el.textContent || '').trim()));
                    return document.querySelector('[data-composer-markdown][contenteditable="true"]') !== null ||
                           document.getElementById('prompt-textarea') !== null ||
                           document.querySelector('[data-testid="login-form"]') !== null ||
                           /\/(auth|login|signup)(\/|$)/i.test(window.location.pathname) ||
                           hasAuthButton;
                }"#
            }
            Provider::Gemini => {
                r#"() => {
                    return document.querySelector('div[role="textbox"][aria-label*="Gemini"]') !== null ||
                           document.querySelector('rich-textarea [contenteditable="true"]') !== null ||
                           document.querySelector('.ql-editor[contenteditable="true"]') !== null ||
                           document.querySelector('a[href*="accounts.google.com"]') !== null ||
                           /Sign in|登入/.test(document.body.innerText || '');
                }"#
            }
            Provider::Claude => {
                r#"() => {
                    return document.querySelector('div[contenteditable="true"][data-testid="chat-input"]') !== null ||
                           document.querySelector('div[contenteditable="true"].ProseMirror') !== null ||
                           document.querySelector('[data-testid="login-with-google"]') !== null ||
                           window.location.pathname.startsWith('/login') ||
                           /Sign in|登入/.test(document.body.innerText || '');
                }"#
            }
            Provider::Grok => {
                r#"() => {
                    return document.querySelector('[data-testid="chat-input"] [role="textbox"]') !== null ||
                           document.querySelector('[role="textbox"][contenteditable="true"][aria-label*="Ask Grok"]') !== null ||
                           document.querySelector('textarea[aria-label*="Grok"]') !== null ||
                           document.querySelector('button[data-testid="chat-submit"]') !== null ||
                           document.querySelector('a[href*="/sign-in"], a[href*="/login"]') !== null ||
                           /Sign in|Log in|登入/i.test(document.body.innerText || '');
                }"#
            }
        }
    }

    fn login_signals_js(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r#"async () => {
                    const isVisible = (el) => {
                        if (!el) return false;
                        const style = window.getComputedStyle(el);
                        const rect = el.getBoundingClientRect();
                        return style.display !== 'none' &&
                            style.visibility !== 'hidden' &&
                            style.opacity !== '0' &&
                            rect.width > 0 &&
                            rect.height > 0;
                    };

                    const textFor = (el) => [
                        el.getAttribute('aria-label'),
                        el.getAttribute('title'),
                        el.textContent
                    ].filter(Boolean).join(' ').trim();

                    const readSignals = () => {
                        const visibleAuthButton = Array.from(document.querySelectorAll('a, button'))
                            .some((el) => {
                                if (!isVisible(el)) return false;
                                const text = textFor(el);
                                return /^(log in|login|sign in|sign up|登入|登錄|登录|註冊|注册)$/i.test(text);
                            });

                        const composer = document.querySelector('[data-composer-markdown][contenteditable="true"]') ||
                            document.querySelector('#prompt-textarea') ||
                            document.querySelector('[data-testid="composer-text-input"]') ||
                            document.querySelector('textarea[placeholder*="Message"]') ||
                            document.querySelector('textarea[placeholder*="訊息"]') ||
                            document.querySelector('[contenteditable="true"]');

                        const accountMenu = document.querySelector('[data-testid="profile-button"]') ||
                            document.querySelector('[data-testid="account-menu-button"]') ||
                            document.querySelector('[data-testid="user-menu-button"]') ||
                            document.querySelector('button[aria-label*="Profile"]') ||
                            document.querySelector('button[aria-label*="profile"]') ||
                            document.querySelector('button[aria-label*="Account"]') ||
                            document.querySelector('button[aria-label*="account"]') ||
                            document.querySelector('button[aria-label*="User"]') ||
                            document.querySelector('button[aria-label*="user"]') ||
                            document.querySelector('button[aria-label*="帳戶"]') ||
                            document.querySelector('button[aria-label*="使用者"]') ||
                            document.querySelector('button[aria-label*="個人檔案"]') ||
                            document.querySelector('button[aria-label*="个人资料"]');

                        return {
                            account: isVisible(accountMenu),
                            auth_control: Boolean(visibleAuthButton),
                            auth_path: /\/(auth|login|signup)(\/|$)/i.test(window.location.pathname),
                            composer: isVisible(composer)
                        };
                    };

                    let signals = readSignals();
                    let signature = JSON.stringify(signals);
                    const startedAt = Date.now();
                    let stableSince = startedAt;
                    let stable = false;
                    const earliestDecision = startedAt + 2000;
                    const deadline = Date.now() + 5000;
                    while (!signals.account && !signals.auth_path && Date.now() < deadline) {
                        await new Promise((resolve) => setTimeout(resolve, 250));
                        const nextSignals = readSignals();
                        const nextSignature = JSON.stringify(nextSignals);
                        if (nextSignature !== signature) {
                            signature = nextSignature;
                            stableSince = Date.now();
                        }
                        signals = nextSignals;
                        if (Date.now() >= earliestDecision && Date.now() - stableSince >= 750) {
                            stable = true;
                            break;
                        }
                    }

                    return { ...signals, stable };
                }"#
            }
            Provider::Gemini => {
                r#"() => {
                    const isVisible = (el) => {
                        if (!el) return false;
                        const style = window.getComputedStyle(el);
                        const rect = el.getBoundingClientRect();
                        return style.display !== 'none' &&
                            style.visibility !== 'hidden' &&
                            style.opacity !== '0' &&
                            rect.width > 0 &&
                            rect.height > 0;
                    };
                    const composer = document.querySelector('div[role="textbox"][aria-label*="Gemini"]') ||
                        document.querySelector('rich-textarea [contenteditable="true"]') ||
                        document.querySelector('.ql-editor[contenteditable="true"]');
                    const accountEl = document.querySelector('a[href*="accounts.google.com/SignOutOptions"]') ||
                        document.querySelector('a[aria-label*="Google 帳戶"]') ||
                        document.querySelector('a[aria-label*="Google Account"]');
                    const hasAccount = accountEl && (accountEl.href?.includes('SignOutOptions') || accountEl.closest('header') !== null);
                    const signIn = Array.from(document.querySelectorAll('a, button'))
                        .some((el) => isVisible(el) && /Sign in|登入/.test([
                                el.getAttribute('aria-label'),
                                el.textContent
                            ].filter(Boolean).join(' ')));
                    const authPath = /\/(auth|login|signin|signup)(\/|$)/i.test(window.location.pathname);
                    return {
                        account: Boolean(hasAccount),
                        auth_control: Boolean(signIn),
                        auth_path: authPath,
                        composer: Boolean(composer),
                        stable: true
                    };
                }"#
            }
            Provider::Claude => {
                r#"() => {
                    const isVisible = (el) => {
                        if (!el) return false;
                        const style = window.getComputedStyle(el);
                        const rect = el.getBoundingClientRect();
                        return style.display !== 'none' &&
                            style.visibility !== 'hidden' &&
                            style.opacity !== '0' &&
                            rect.width > 0 &&
                            rect.height > 0;
                    };
                    const composer = document.querySelector('div[contenteditable="true"][data-testid="chat-input"]') ||
                        document.querySelector('div[contenteditable="true"].ProseMirror');
                    const account = document.querySelector('[data-testid="user-menu-button"]') ||
                        document.querySelector('button[aria-label*="User menu"]') ||
                        document.querySelector('button[aria-label*="Account"]');
                    const signIn = document.querySelector('[data-testid="login-with-google"]') ||
                        Array.from(document.querySelectorAll('a, button'))
                            .find((el) => isVisible(el) && /^(log in|login|sign in|sign up|登入|註冊)$/i.test([
                                    el.getAttribute('aria-label'),
                                    el.textContent
                                ].filter(Boolean).join(' ').trim()));
                    const authPath = /^\/(login|signup|magic-link)(\/|$)/i.test(window.location.pathname);
                    return {
                        account: isVisible(account),
                        auth_control: Boolean(signIn),
                        auth_path: authPath,
                        composer: Boolean(composer),
                        stable: true
                    };
                }"#
            }
            Provider::Grok => {
                r#"() => {
                    const isVisible = (el) => {
                        if (!el) return false;
                        const style = window.getComputedStyle(el);
                        const rect = el.getBoundingClientRect();
                        return style.display !== 'none' && style.visibility !== 'hidden' &&
                            style.opacity !== '0' && rect.width > 0 && rect.height > 0;
                    };
                    const composerSelectors = [
                        'textarea[aria-label*="Grok"]',
                        '[role="textbox"][contenteditable="true"][aria-label*="Ask Grok"]',
                        '[data-testid="chat-input"] [role="textbox"]'
                    ];
                    const composer = composerSelectors
                        .flatMap((selector) => Array.from(document.querySelectorAll(selector)))
                        .find((el) => isVisible(el) && !el.disabled && el.getAttribute('aria-disabled') !== 'true');
                    const account = Array.from(document.querySelectorAll('button[aria-haspopup="menu"]'))
                        .find((el) => {
                            const label = [el.getAttribute('aria-label'), el.textContent].filter(Boolean).join(' ').trim();
                            return isVisible(el) && label.length > 0 &&
                                !/model|選擇模型|附加|attach|more actions|settings|設定|設置|privacy|搜尋|search/i.test(label);
                        });
                    const isConversationContent = (el) => Boolean(el.closest(
                        '[data-testid="assistant-message"], [data-testid="user-message"], [data-testid^="response-"], [data-testid*="message"], [data-message-author-role]'
                    ));
                    const signIn = Array.from(document.querySelectorAll('a, button'))
                        .some((el) => {
                            if (!isVisible(el) || isConversationContent(el)) return false;
                            const label = [el.getAttribute('aria-label'), el.textContent].filter(Boolean).join(' ').trim();
                            const href = el.getAttribute('href') || '';
                            if (/^(log in|login|sign in|sign up|continue with x|登入|登錄|登录|註冊)$/i.test(label)) {
                                return true;
                            }
                            if (!href) return false;
                            try {
                                const url = new URL(href, window.location.href);
                                return url.origin === window.location.origin &&
                                    /^\/(sign-in|sign-up|login|signup)(\/|$)/i.test(url.pathname);
                            } catch (e) {
                                return false;
                            }
                        });
                    const authPath = /^\/(login|sign-in|sign-up|signup|auth)(\/|$)/i.test(window.location.pathname);
                    return {
                        account: Boolean(account),
                        auth_control: Boolean(signIn),
                        auth_path: authPath,
                        composer: isVisible(composer),
                        stable: true
                    };
                }"#
            }
        }
    }

    fn assistant_selector(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                "[data-message-author-role=\"assistant\"], .agent-turn, [data-content-search-unit-key$=\":assistant\"], [data-chatgpt-search-message-ids]:has([data-testid=\"generated-image-gallery\"])"
            }
            Provider::Gemini => "model-response",
            Provider::Claude => ".font-claude-response",
            Provider::Grok => "[data-testid=\"assistant-message\"]",
        }
    }

    fn latest_response_selector(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                "[data-message-author-role=\"assistant\"], .agent-turn, [data-content-search-unit-key$=\":assistant\"], [data-chatgpt-search-message-ids]:has([data-testid=\"generated-image-gallery\"]), model-response, .model-response, [data-test-id*=\"response\"], [data-testid*=\"response\"]"
            }
            Provider::Gemini => "model-response",
            Provider::Claude => ".font-claude-response",
            Provider::Grok => "[data-testid=\"assistant-message\"]",
        }
    }

    fn response_content_selector(self) -> &'static str {
        match self {
            Provider::ChatGpt => "[data-markdown-text-style=\"assistant-message\"]",
            Provider::Gemini => {
                "message-content, .markdown, structured-content-container.model-response-text"
            }
            Provider::Claude => ".standard-markdown, .font-claude-response-body",
            Provider::Grok => ":scope > div.relative",
        }
    }

    fn composer_selectors_json(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r##"[
                    "[data-composer-markdown][contenteditable=\"true\"]",
                    "#prompt-textarea"
                ]"##
            }
            Provider::Gemini => {
                r#"[
                    "div[role=\"textbox\"][aria-label*=\"Gemini\"]",
                    "rich-textarea [contenteditable=\"true\"]",
                    ".ql-editor[contenteditable=\"true\"]"
                ]"#
            }
            Provider::Claude => {
                r#"[
                    "div[contenteditable=\"true\"][data-testid=\"chat-input\"]",
                    "div[contenteditable=\"true\"].ProseMirror",
                    "div[aria-label*=\"Claude\"][contenteditable=\"true\"]"
                ]"#
            }
            Provider::Grok => {
                r#"[
                    "textarea[aria-label*=\"Grok\"]",
                    "[role=\"textbox\"][contenteditable=\"true\"][aria-label*=\"Ask Grok\"]",
                    "[data-testid=\"chat-input\"] [role=\"textbox\"]"
                ]"#
            }
        }
    }

    fn send_button_selectors_json(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r##"[
                    "[data-testid=\"send-button\"]",
                    "#composer-submit-button",
                    "form[data-chatgpt-composer] button[type=\"submit\"]",
                    "button[aria-label*=\"Send\"]",
                    "button[aria-label*=\"傳送\"]",
                    "button[aria-label*=\"发送\"]"
                ]"##
            }
            Provider::Gemini => {
                r#"[
                    "button[aria-label=\"傳送訊息\"]",
                    "button[aria-label=\"Submit\"]",
                    "button[aria-label*=\"Send\"]",
                    "button[aria-label*=\"傳送\"]",
                    "button[aria-label*=\"提交\"]"
                ]"#
            }
            Provider::Claude => {
                r#"[
                    "button[aria-label=\"Send message\"]",
                    "button[aria-label*=\"Send\"]",
                    "button[aria-label*=\"傳送\"]"
                ]"#
            }
            Provider::Grok => r#"["[data-testid=\"chat-submit\"]"]"#,
        }
    }

    fn stop_button_selectors_json(self) -> &'static str {
        match self {
            Provider::ChatGpt => {
                r##"[
                    "[data-testid=\"stop-button\"]",
                    "#composer-stop-button",
                    "button[aria-label=\"Stop generating\"]",
                    "button[aria-label*=\"Stop\"]",
                    "button[aria-label*=\"停止\"]"
                ]"##
            }
            Provider::Gemini => {
                r#"[
                    "button[aria-label=\"停止回覆\"]",
                    "button[aria-label*=\"Stop\"]",
                    "button[aria-label*=\"停止\"]"
                ]"#
            }
            Provider::Claude => {
                r#"[
                    "button[aria-label=\"Stop response\"]",
                    "button[aria-label*=\"Stop\"]",
                    "button[aria-label*=\"停止\"]"
                ]"#
            }
            Provider::Grok => {
                r#"["button[aria-label=\"停止模型響應\"]","button[aria-label*=\"停止\"]","button[aria-label=\"Stop response\"]","button[aria-label=\"Stop generating\"]","button[aria-label*=\"Stop\"]"]"#
            }
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Provider::ChatGpt => write!(f, "chatgpt"),
            Provider::Gemini => write!(f, "gemini"),
            Provider::Claude => write!(f, "claude"),
            Provider::Grok => write!(f, "grok"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReasoningRequest {
    ChatGptAuto,
    ChatGptInstant,
    ChatGptMedium,
    ChatGptHigh,
    ChatGptExtraHigh,
    GeminiExtended,
}

impl ReasoningRequest {
    fn target_aliases(self) -> &'static [&'static str] {
        match self {
            ReasoningRequest::ChatGptAuto => &["auto", "自動", "智慧"],
            ReasoningRequest::ChatGptInstant => &["instant", "即時", "即时"],
            ReasoningRequest::ChatGptMedium => &["medium", "中", "中等"],
            ReasoningRequest::ChatGptHigh => &["high", "高"],
            ReasoningRequest::ChatGptExtraHigh => {
                &["extra high", "xhigh", "very high", "max", "極高", "极高"]
            }
            ReasoningRequest::GeminiExtended => &["extended thinking", "延伸思考"],
        }
    }

    fn verification_aliases(self) -> &'static [&'static str] {
        match self {
            ReasoningRequest::GeminiExtended => {
                &["extended thinking", "延伸思考", "pro extended", "pro 延伸"]
            }
            _ => self.target_aliases(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SelectionPlan {
    model: Option<String>,
    reasoning: Option<ReasoningRequest>,
    used_legacy_model: bool,
}

fn normalize_option_label(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|character| character.is_alphanumeric())
        .collect()
}

fn parse_chatgpt_reasoning(value: &str) -> Option<ReasoningRequest> {
    match normalize_option_label(value).as_str() {
        "auto" | "自動" | "智慧" => Some(ReasoningRequest::ChatGptAuto),
        "instant" | "即時" | "即时" => Some(ReasoningRequest::ChatGptInstant),
        "medium" | "中" | "中等" => Some(ReasoningRequest::ChatGptMedium),
        "high" | "高" => Some(ReasoningRequest::ChatGptHigh),
        "xhigh" | "extrahigh" | "veryhigh" | "極高" | "极高" => {
            Some(ReasoningRequest::ChatGptExtraHigh)
        }
        _ => None,
    }
}

fn parse_gemini_reasoning(value: &str) -> Option<ReasoningRequest> {
    match normalize_option_label(value).as_str() {
        "extended" | "extendedthinking" | "延伸思考" | "proextended" | "pro延伸" => {
            Some(ReasoningRequest::GeminiExtended)
        }
        _ => None,
    }
}

fn grok_mode_aliases(value: &str) -> Option<&'static [&'static str]> {
    match normalize_option_label(value).as_str() {
        "auto" | "automatic" | "自動" => Some(&["auto", "automatic", "自動"]),
        "fast" | "quick" | "快速" => Some(&["fast", "quick", "快速"]),
        "expert" | "專家" => Some(&["expert", "專家"]),
        "build" => Some(&["build"]),
        "heavy" | "重型" => Some(&["heavy", "重型"]),
        _ => None,
    }
}

fn is_gemini_pro_model(model: &str) -> bool {
    let normalized = normalize_option_label(model);
    if normalized == "pro" {
        return true;
    }

    normalized.strip_suffix("pro").is_some_and(|version| {
        !version.is_empty() && version.chars().all(|character| character.is_ascii_digit())
    })
}

fn resolve_selection_plan(
    provider: Provider,
    model: Option<&str>,
    reasoning: Option<&str>,
) -> Result<SelectionPlan, String> {
    let raw_model = model.map(str::trim);
    if raw_model == Some("") {
        return Err("Empty model name".to_string());
    }
    let model = raw_model.map(str::to_string);

    let raw_reasoning = reasoning.map(str::trim);
    if raw_reasoning == Some("") {
        return Err("Empty reasoning value".to_string());
    }

    let explicit_reasoning = match (provider, raw_reasoning) {
        (_, None) => None,
        (Provider::ChatGpt, Some(value)) => Some(parse_chatgpt_reasoning(value).ok_or_else(|| {
            format!(
                "Unsupported ChatGPT reasoning '{value}'. Supported values: auto, instant, medium, high, xhigh"
            )
        })?),
        (Provider::Gemini, Some(value)) => Some(parse_gemini_reasoning(value).ok_or_else(|| {
            format!("Unsupported Gemini reasoning '{value}'. Supported value: extended")
        })?),
        (Provider::Claude, Some(_)) => {
            return Err(
                "Claude does not support --reasoning; use --model for Sonnet, Opus, or Haiku"
                    .to_string(),
            );
        }
        (Provider::Grok, Some(_)) => {
            return Err("Grok does not support --reasoning; use --model to select a Grok mode".to_string());
        }
    };

    let legacy_reasoning = match (provider, model.as_deref()) {
        (Provider::ChatGpt, Some(value)) => parse_chatgpt_reasoning(value),
        (Provider::Gemini, Some(value)) => parse_gemini_reasoning(value),
        (Provider::Claude | Provider::Grok, _) | (_, None) => None,
    };

    if explicit_reasoning.is_some() && legacy_reasoning.is_some() {
        return Err(
            "A reasoning-like --model value cannot be combined with --reasoning; move the reasoning value to --reasoning"
                .to_string(),
        );
    }

    let (model, reasoning, used_legacy_model) = if let Some(legacy) = legacy_reasoning {
        (None, Some(legacy), true)
    } else {
        (model, explicit_reasoning, false)
    };

    if provider == Provider::Gemini
        && reasoning == Some(ReasoningRequest::GeminiExtended)
        && model
            .as_deref()
            .is_some_and(|value| !is_gemini_pro_model(value))
    {
        return Err(
            "Gemini Extended Thinking is incompatible with non-Pro models; omit --model or select a Pro model"
                .to_string(),
        );
    }

    Ok(SelectionPlan {
        model,
        reasoning,
        used_legacy_model,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct ChatGptAgentPrompt<'a> {
    agent_mention: &'a str,
    body: &'a str,
}

fn parse_chatgpt_agent_prompt(prompt: &str) -> Option<ChatGptAgentPrompt<'_>> {
    let rest = prompt.strip_prefix('@')?;
    let mut agent_chars = 0usize;

    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() {
            if agent_chars == 0 || agent_chars > 10 {
                return None;
            }

            let body = rest[idx + ch.len_utf8()..].trim_start_matches(char::is_whitespace);
            if body.is_empty() {
                return None;
            }

            return Some(ChatGptAgentPrompt {
                agent_mention: &prompt[..idx + 1],
                body,
            });
        }

        agent_chars += 1;
        if agent_chars > 10 {
            return None;
        }
    }

    None
}

#[derive(Parser)]
#[command(name = "ask-bridge")]
#[command(version = "0.3.1")]
#[command(disable_version_flag = true)]
#[command(about = "AI browser CLI - Ask ChatGPT, Gemini, Claude or Grok from your Terminal with your subscription", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// The prompt to send to the selected provider.
    /// If standard input is piped and this value is present, they are combined as:
    /// `prompt + "\\n\\n" + stdin`.
    prompt: Option<String>,

    /// AI provider to automate. Overrides ~/.config/ask-bridge/config.json.
    #[arg(long, short = 'p', value_enum, global = true)]
    provider: Option<Provider>,

    /// Browser executable to launch instead of Google Chrome (any Chromium-based
    /// browser, e.g. ego lite, Brave, Edge, Chromium). Overrides the
    /// ASK_BRIDGE_BROWSER_PATH environment variable and ~/.config/ask-bridge/config.json.
    /// With the `config` subcommand, persists the value to config.json; an empty
    /// value clears the configured browser path.
    #[arg(long = "browser-path", value_name = "PATH", global = true)]
    browser_path: Option<String>,

    /// Browser profile directory. Overrides the ASK_BRIDGE_BROWSER_PROFILE_DIR
    /// environment variable and ~/.config/ask-bridge/config.json. When a custom
    /// browser is configured without a profile directory, a per-browser profile
    /// under ~/.config/ask-bridge/<browser>-profile is used. With the `config`
    /// subcommand, persists the value to config.json; an empty value clears it.
    #[arg(long = "browser-profile-dir", value_name = "DIR", global = true)]
    browser_profile_dir: Option<String>,

    /// Run Chrome in headless mode. Defaults to true.
    #[arg(long, require_equals = true, num_args = 0..=1, default_value = "true", default_missing_value = "true")]
    headless: bool,

    /// Create a brand new provider session in a new tab while preserving existing tabs.
    #[arg(long, default_value_t = false)]
    new: bool,

    /// Start a temporary chat that is not kept in the provider's normal chat
    /// history (ChatGPT/Gemini "Temporary chat", Claude "Incognito chat").
    /// Implies --new. ask-bridge verifies the provider is actually in
    /// temporary mode before sending and aborts without sending otherwise.
    #[arg(long, default_value_t = false, conflicts_with = "session")]
    temporary: bool,

    /// Resume an existing conversation by provider session ID or full conversation URL.
    #[arg(
        long = "session",
        visible_aliases = ["session-id", "session-url"],
        value_name = "URL_OR_ID",
        conflicts_with = "new"
    )]
    session: Option<String>,

    /// Print version information.
    #[arg(
        long = "version",
        short = 'v',
        short_alias = 'V',
        action = ArgAction::Version
    )]
    _version: (),

    /// Print verbose debugging status messages.
    #[arg(long, default_value_t = false)]
    verbose: bool,

    /// Write the final response in Markdown format to the specified file.
    #[arg(long, short, value_name = "FILE")]
    output: Option<String>,

    /// Write the downloaded images to the specified folder or file path.
    #[arg(long, short = 'i', value_name = "IMAGE_PATH")]
    image_output: Option<String>,

    /// Attach one or more local image files to the prompt (can be specified multiple times).
    #[arg(long = "image", value_name = "IMAGE_FILE", num_args = 1)]
    images: Vec<String>,

    /// Attach one or more local document files (PDF, Word, Excel, text, etc.) to the prompt
    /// (can be specified multiple times).
    #[arg(long = "file", value_name = "FILE", num_args = 1)]
    files: Vec<String>,

    /// Maximum time in seconds to wait for the provider response.
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
    timeout: u64,

    /// Switch the provider model before sending the prompt.
    /// Match the primary menu label case- and punctuation-insensitively;
    /// subtitles and badges are ignored.
    #[arg(long = "model", value_name = "MODEL")]
    model: Option<String>,

    /// Select provider-specific reasoning separately from the model.
    /// ChatGPT: auto, instant, medium, high, xhigh. Gemini: extended. Claude and Grok: unsupported.
    #[arg(long = "reasoning", value_name = "REASONING")]
    reasoning: Option<String>,
}

#[derive(Subcommand, Clone)]
enum Commands {
    /// Open Chrome browser, optionally navigate to a URL, and copy the latest response
    #[command(hide = true)]
    Open {
        /// Optional conversation URL to open before copying the latest response.
        url: Option<String>,
    },
    /// Retrieve the latest response from the selected provider (defaults to headless)
    #[command(hide = true)]
    Get {
        /// Optional conversation URL to fetch before copying the latest response.
        url: Option<String>,
        /// Print verbose debugging status messages.
        #[arg(long, default_value_t = false)]
        verbose: bool,
    },
    /// Open Chrome browser and wait for manual login
    Login,
    /// Close the managed Chrome browser instance
    Close,
    /// Set or show global defaults (provider, browser path, browser profile directory).
    Config,
    /// Reinstall ask-bridge using the recommended README installation command
    Update,
    /// Dump the current browser tab HTML for debugging
    #[command(hide = true)]
    Dump,
    /// Take a screenshot of the current browser tab for debugging
    #[command(hide = true)]
    Screenshot,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AppConfig {
    provider: Option<String>,
    #[serde(alias = "browserPath")]
    browser_path: Option<String>,
    #[serde(alias = "browserProfileDir")]
    browser_profile_dir: Option<String>,
}

fn config_file_path() -> Result<PathBuf, String> {
    let mut config_path = home::home_dir().ok_or("Could not locate home directory")?;
    config_path.push(".config/ask-bridge/config.json");
    Ok(config_path)
}

fn parse_configured_provider(content: &str) -> Result<Option<Provider>, String> {
    let config: AppConfig =
        serde_json::from_str(content).map_err(|e| format!("Failed to parse config.json: {}", e))?;

    match config.provider {
        Some(provider) => Provider::from_config_value(&provider)
            .map(Some)
            .ok_or_else(|| format!("Invalid provider in config.json: {}", provider)),
        None => Ok(None),
    }
}

fn load_configured_provider() -> Result<Option<Provider>, String> {
    let config_path = config_file_path()?;
    if !config_path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&config_path).map_err(|e| {
        format!(
            "Failed to read config file {}: {}",
            config_path.to_string_lossy(),
            e
        )
    })?;

    parse_configured_provider(&content).map_err(|e| {
        format!(
            "{}. Expected format: {{\"provider\":\"chatgpt\"}}, {{\"provider\":\"gemini\"}}, {{\"provider\":\"claude\"}}, or {{\"provider\":\"grok\"}}",
            e
        )
    })
}

/// Browser executable / profile overrides (issue #36). Resolution order,
/// highest first: CLI flags (`--browser-path` / `--browser-profile-dir`),
/// environment variables (`ASK_BRIDGE_BROWSER_PATH` /
/// `ASK_BRIDGE_BROWSER_PROFILE_DIR`), config.json (`browserPath` /
/// `browserProfileDir`), then Google Chrome auto-detection with the default
/// `chrome-profile` directory.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct BrowserSettings {
    browser_path: Option<String>,
    profile_dir: Option<String>,
}

fn normalize_setting(value: Option<String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

fn parse_browser_settings(content: &str) -> Result<BrowserSettings, String> {
    let config: AppConfig =
        serde_json::from_str(content).map_err(|e| format!("Failed to parse config.json: {}", e))?;

    Ok(BrowserSettings {
        browser_path: normalize_setting(config.browser_path),
        profile_dir: normalize_setting(config.browser_profile_dir),
    })
}

fn load_config_browser_settings() -> Result<BrowserSettings, String> {
    let config_path = config_file_path()?;
    if !config_path.exists() {
        return Ok(BrowserSettings::default());
    }

    let content = std::fs::read_to_string(&config_path).map_err(|e| {
        format!(
            "Failed to read config file {}: {}",
            config_path.to_string_lossy(),
            e
        )
    })?;

    parse_browser_settings(&content)
}

fn browser_settings_with_env(
    cli_path: Option<&str>,
    cli_profile_dir: Option<&str>,
    env_path: Option<String>,
    env_profile_dir: Option<String>,
    configured: BrowserSettings,
) -> BrowserSettings {
    BrowserSettings {
        browser_path: normalize_setting(cli_path.map(|v| v.to_string()))
            .or_else(|| normalize_setting(env_path))
            .or(configured.browser_path),
        profile_dir: normalize_setting(cli_profile_dir.map(|v| v.to_string()))
            .or_else(|| normalize_setting(env_profile_dir))
            .or(configured.profile_dir),
    }
}

fn resolve_browser_settings(
    cli_path: Option<&str>,
    cli_profile_dir: Option<&str>,
) -> Result<BrowserSettings, String> {
    let configured = load_config_browser_settings()?;
    Ok(browser_settings_with_env(
        cli_path,
        cli_profile_dir,
        std::env::var("ASK_BRIDGE_BROWSER_PATH").ok(),
        std::env::var("ASK_BRIDGE_BROWSER_PROFILE_DIR").ok(),
        configured,
    ))
}

/// A configured browser path must exist: silently falling back to Google
/// Chrome would run a different browser than the user configured (issue #36).
fn validate_configured_browser_path(path: &str) -> Result<String, String> {
    if std::path::Path::new(path).exists() {
        Ok(path.to_string())
    } else {
        Err(format!(
            "Configured browser path does not exist: {}. Fix ASK_BRIDGE_BROWSER_PATH / browserPath, or remove the setting to use Google Chrome auto-detection.",
            path
        ))
    }
}

fn resolve_browser_path(settings: &BrowserSettings) -> Result<String, String> {
    match &settings.browser_path {
        Some(path) => validate_configured_browser_path(path),
        None => find_chrome_path(),
    }
}

/// Derives the per-browser profile name from a browser executable path, e.g.
/// `/Applications/ego lite.app/Contents/MacOS/ego lite` -> `ego-lite`,
/// `C:\Program Files\Brave\brave.exe` -> `brave`.
fn browser_profile_stem(browser_path: &str) -> String {
    let normalized = browser_path.replace('\\', "/");
    let file_name = normalized
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("browser");
    let stem = file_name.split('.').next().unwrap_or(file_name);
    let sanitized: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('-');
    if trimmed.is_empty() {
        "browser".to_string()
    } else {
        trimmed.to_string()
    }
}

fn effective_provider(
    cli_provider: Option<Provider>,
    configured_provider: Option<Provider>,
) -> Provider {
    cli_provider
        .or(configured_provider)
        .unwrap_or(Provider::ChatGpt)
}

fn resolve_provider_with<F>(
    cli_provider: Option<Provider>,
    load_provider: F,
) -> Result<Provider, String>
where
    F: FnOnce() -> Result<Option<Provider>, String>,
{
    if let Some(provider) = cli_provider {
        return Ok(provider);
    }

    Ok(effective_provider(None, load_provider()?))
}

fn resolve_provider(cli_provider: Option<Provider>) -> Result<Provider, String> {
    resolve_provider_with(cli_provider, load_configured_provider)
}

/// Merges `updates` into a config.json object: `Some(value)` sets the key,
/// `None` removes it. Other existing keys are preserved, so setting the
/// provider never discards browser settings and vice versa.
fn merge_config_fields(
    object: &mut serde_json::Map<String, serde_json::Value>,
    updates: &[(&str, Option<serde_json::Value>)],
) {
    for (key, value) in updates {
        match value {
            Some(value) => {
                object.insert(key.to_string(), value.clone());
            }
            None => {
                object.remove(*key);
            }
        }
    }
}

fn write_config_fields(updates: &[(&str, Option<serde_json::Value>)]) -> Result<PathBuf, String> {
    let config_path = config_file_path()?;
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed to create config directory {}: {}",
                parent.to_string_lossy(),
                e
            )
        })?;
    }

    let mut object = if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).map_err(|e| {
            format!(
                "Failed to read config file {}: {}",
                config_path.to_string_lossy(),
                e
            )
        })?;
        if content.trim().is_empty() {
            serde_json::Map::new()
        } else {
            serde_json::from_str::<serde_json::Value>(&content)
                .map_err(|e| format!("Failed to parse config.json: {}", e))?
                .as_object()
                .cloned()
                .ok_or_else(|| "Failed to parse config.json: expected a JSON object".to_string())?
        }
    } else {
        serde_json::Map::new()
    };

    merge_config_fields(&mut object, updates);

    let content = serde_json::to_string_pretty(&serde_json::Value::Object(object))
        .map_err(|e| format!("Failed to serialize config: {}", e))?;
    std::fs::write(&config_path, format!("{}\n", content)).map_err(|e| {
        format!(
            "Failed to write config file {}: {}",
            config_path.to_string_lossy(),
            e
        )
    })?;

    Ok(config_path)
}

fn write_global_provider_config(provider: Provider) -> Result<(), String> {
    let config_path =
        write_config_fields(&[("provider", Some(serde_json::json!(provider.to_string())))])?;

    println!(
        "Set default provider to '{}' in {}",
        provider,
        config_path.to_string_lossy()
    );

    Ok(())
}

fn run_config_command(
    cli_provider: Option<Provider>,
    browser_path_arg: Option<String>,
    browser_profile_dir_arg: Option<String>,
) -> Result<(), String> {
    let mut changed = false;

    if let Some(provider) = cli_provider {
        write_global_provider_config(provider)?;
        changed = true;
    }

    if let Some(raw_path) = browser_path_arg {
        match normalize_setting(Some(raw_path)) {
            Some(path) => {
                // Fail fast instead of persisting a path that can never launch.
                validate_configured_browser_path(&path)?;
                let config_path =
                    write_config_fields(&[("browserPath", Some(serde_json::json!(path)))])?;
                println!(
                    "Set browser path to '{}' in {}",
                    path,
                    config_path.to_string_lossy()
                );
            }
            None => {
                let config_path = write_config_fields(&[("browserPath", None)])?;
                println!("Cleared browser path in {}", config_path.to_string_lossy());
            }
        }
        changed = true;
    }

    if let Some(raw_dir) = browser_profile_dir_arg {
        match normalize_setting(Some(raw_dir)) {
            Some(dir) => {
                let path = std::path::Path::new(&dir);
                if path.exists() && !path.is_dir() {
                    return Err(format!(
                        "Browser profile directory is not a directory: {}",
                        dir
                    ));
                }
                let config_path =
                    write_config_fields(&[("browserProfileDir", Some(serde_json::json!(dir)))])?;
                println!(
                    "Set browser profile directory to '{}' in {}",
                    dir,
                    config_path.to_string_lossy()
                );
            }
            None => {
                let config_path = write_config_fields(&[("browserProfileDir", None)])?;
                println!(
                    "Cleared browser profile directory in {}",
                    config_path.to_string_lossy()
                );
            }
        }
        changed = true;
    }

    if changed {
        return Ok(());
    }

    let config_path = config_file_path()?;
    let configured_provider = load_configured_provider()?;
    match configured_provider {
        Some(provider) => {
            println!("Current default provider: {}", provider);
        }
        None => {
            println!("No default provider configured.");
            println!("The effective provider is ChatGPT.");
        }
    }
    let configured_browser = load_config_browser_settings()?;
    match &configured_browser.browser_path {
        Some(path) => println!("Configured browser path: {}", path),
        None => println!("Browser path: Google Chrome (auto-detected)"),
    }
    match &configured_browser.profile_dir {
        Some(dir) => println!("Configured browser profile directory: {}", dir),
        None => match &configured_browser.browser_path {
            Some(path) => println!(
                "Browser profile directory: ~/.config/ask-bridge/{}-profile (per-browser default)",
                browser_profile_stem(path)
            ),
            None => println!("Browser profile directory: ~/.config/ask-bridge/chrome-profile"),
        },
    }
    if let Ok(value) = std::env::var("ASK_BRIDGE_BROWSER_PATH") {
        if let Some(value) = normalize_setting(Some(value)) {
            println!(
                "Environment ASK_BRIDGE_BROWSER_PATH overrides the configured browser path: {}",
                value
            );
        }
    }
    if let Ok(value) = std::env::var("ASK_BRIDGE_BROWSER_PROFILE_DIR") {
        if let Some(value) = normalize_setting(Some(value)) {
            println!(
                "Environment ASK_BRIDGE_BROWSER_PROFILE_DIR overrides the configured profile directory: {}",
                value
            );
        }
    }
    if config_path.exists() {
        println!("Config file: {}", config_path.to_string_lossy());
    } else {
        println!(
            "Config file not created yet: {}",
            config_path.to_string_lossy()
        );
    }
    println!(
        "Set default provider with: ask-bridge config --provider <chatgpt|gemini|claude|grok>"
    );
    println!(
        "Set browser with: ask-bridge config --browser-path <PATH> [--browser-profile-dir <DIR>]"
    );
    println!("This is a one-time override example: ask-bridge --provider gemini <prompt>");
    Ok(())
}

fn run_update_command() -> Result<(), String> {
    println!("Running ask-bridge update via official installer...");
    println!("Progress: downloading installer and updating binary.");

    #[cfg(target_os = "windows")]
    let status = {
        let current_exe = std::env::current_exe()
            .map_err(|e| format!("Failed to locate current executable path: {}", e))?;
        let update_exe = current_exe
            .parent()
            .ok_or_else(|| "Failed to determine ask-bridge executable directory".to_string())?
            .join("ask-bridge-update.exe");

        if update_exe.exists() {
            let child = Command::new(update_exe)
                .arg(format!("--parent-pid={}", std::process::id()))
                .arg("--wait-seconds=30")
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| format!("Failed to launch ask-bridge-update.exe: {}", e))?;
            println!("Progress: updater started with PID {}.", child.id());
            println!("Progress: update command is running in background.");
            return Ok(());
        }

        println!("ask-bridge-update.exe not found. Falling back to inline installer.");
        Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "irm https://raw.githubusercontent.com/doggy8088/ask-bridge/main/install.ps1 | iex",
            ])
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("Failed to run Windows update command: {}", e))?
    };

    #[cfg(not(target_os = "windows"))]
    let status = Command::new("sh")
        .args([
            "-c",
            "curl -fsSL https://raw.githubusercontent.com/doggy8088/ask-bridge/main/install.sh | bash",
        ])
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("Failed to run macOS/Linux update command: {}", e))?;

    if status.success() {
        println!("Progress: update command completed.");
        Ok(())
    } else {
        Err(format!("Update command failed with exit status {}", status))
    }
}

#[derive(Debug, PartialEq)]
struct Page {
    id: usize,
    url: String,
    selected: bool,
}

fn unique_new_page_id(before: &[Page], after: &[Page]) -> Result<usize, String> {
    let new_page_ids: Vec<usize> = after
        .iter()
        .filter(|candidate| !before.iter().any(|page| page.id == candidate.id))
        .map(|page| page.id)
        .collect();

    match new_page_ids.as_slice() {
        [page_id] => Ok(*page_id),
        [] => {
            Err("Could not identify the newly opened tab; existing tabs were preserved".to_string())
        }
        _ => Err(format!(
            "Could not uniquely identify the newly opened tab (new page IDs: {:?}); existing tabs were preserved",
            new_page_ids
        )),
    }
}

fn resolve_session_target(
    selected_provider: Provider,
    provider_was_explicit: bool,
    session: &str,
) -> Result<(Provider, String), String> {
    let session = session.trim();
    if session.is_empty() {
        return Err("Session ID or URL cannot be empty".to_string());
    }

    if let Ok(url) = Url::parse(session) {
        let session_provider = Provider::from_url(url.as_str()).ok_or_else(|| {
            "Session URL must use HTTPS and belong to chatgpt.com, gemini.google.com, claude.ai, or grok.com"
                .to_string()
        })?;
        if !session_provider.owns_conversation_url(&url) {
            return Err(format!(
                "URL is not a supported {} conversation URL",
                session_provider.display_name()
            ));
        }
        if provider_was_explicit && session_provider != selected_provider {
            return Err(format!(
                "Session URL belongs to {}, but --provider selected {}",
                session_provider.display_name(),
                selected_provider.display_name()
            ));
        }

        return Ok((session_provider, url.to_string()));
    }

    if session.len() > 256
        || !session
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(
            "Session ID may contain only ASCII letters, digits, hyphens, and underscores"
                .to_string(),
        );
    }

    Ok((
        selected_provider,
        selected_provider.conversation_url_from_id(session),
    ))
}

#[derive(Clone, Copy, Debug)]
struct PageLoginState {
    id: usize,
    selected: bool,
    login_state: LoginState,
}

fn preferred_provider_page_id(pages: &[PageLoginState]) -> Option<usize> {
    pages
        .iter()
        .find(|page| page.login_state == LoginState::LoggedIn)
        .or_else(|| pages.iter().find(|page| page.selected))
        .or_else(|| pages.first())
        .map(|page| page.id)
}

fn parse_node_version(output: &str) -> Option<(u64, u64, u64)> {
    let version = output.trim().strip_prefix('v').unwrap_or(output.trim());
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;

    if parts.next().is_some() {
        return None;
    }

    Some((major, minor, patch))
}

fn validate_node_version_output(output: &str) -> Result<(), String> {
    let version = parse_node_version(output).ok_or_else(|| {
        format!(
            "Could not parse Node.js version from '{}'. Install a current Node.js LTS release and retry.",
            output.trim()
        )
    })?;
    let (major, minor, patch) = version;
    let supported = (major == 20 && (minor, patch) >= (19, 0))
        || (major == 22 && (minor, patch) >= (12, 0))
        || major >= 23;

    if supported {
        return Ok(());
    }

    Err(format!(
        "Node.js v{major}.{minor}.{patch} is not supported by {MCP_PACKAGE_SPEC}. Supported versions are ^20.19.0, ^22.12.0, or >=23.0.0. Install a current Node.js LTS release, reopen the terminal, and retry."
    ))
}

fn check_node_runtime() -> Result<(), String> {
    let output = Command::new("node")
        .arg("--version")
        .output()
        .map_err(|e| {
            format!(
                "Failed to run 'node --version': {e}. Install Node.js and ensure it is available in PATH."
            )
        })?;

    if !output.status.success() {
        return Err(format!(
            "'node --version' exited with status {}. Install a current Node.js LTS release and retry.",
            output.status
        ));
    }

    validate_node_version_output(&String::from_utf8_lossy(&output.stdout))
}

/// Pinned chrome-devtools-mcp package spec. `@latest` would make every npx
/// spawn re-resolve the dist-tag against the npm registry, which was observed
/// stalling; with mcp-cli's timeout-less request wait that hung whole runs
/// (2026-07-11). Bump this version deliberately and re-run the e2e check.
const MCP_PACKAGE_SPEC: &str = "chrome-devtools-mcp@1.7.0";

fn build_chrome_devtools_server_config(
    quiet_mcp: bool,
    headless: bool,
    log_path: &str,
    is_windows: bool,
) -> Value {
    let mut mcp_args = vec![
        "-y".to_string(),
        MCP_PACKAGE_SPEC.to_string(),
        "--browser-url=http://127.0.0.1:9223".to_string(),
    ];
    if quiet_mcp {
        mcp_args.push("--no-usage-statistics".to_string());
        mcp_args.push("--no-performance-crux".to_string());
    }
    if headless {
        mcp_args.push("--headless".to_string());
    }
    mcp_args.push("--logFile".to_string());
    mcp_args.push(log_path.to_string());

    let mut chrome_devtools_server = serde_json::json!({
        "command": if is_windows { "npx.cmd" } else { "npx" },
        "args": mcp_args
    });

    if quiet_mcp {
        chrome_devtools_server["env"] = serde_json::json!({
            "NPM_CONFIG_LOGLEVEL": "error",
            "NPM_CONFIG_PROGRESS": "false",
            "NPM_CONFIG_FUND": "false",
            "NPM_CONFIG_AUDIT": "false",
            "NPM_CONFIG_FUNDING": "0",
            "NPM_CONFIG_UPDATE_NOTIFIER": "false",
            "NO_COLOR": "1",
            "CI": "1",
            "NODE_NO_WARNINGS": "1"
        });
    }

    chrome_devtools_server
}

fn write_mcp_config(quiet_mcp: bool, headless: bool) -> Result<String, String> {
    let mut config_dir = home::home_dir().ok_or("Could not locate home directory")?;
    config_dir.push(".config/ask-bridge");
    std::fs::create_dir_all(&config_dir)
        .map_err(|e| format!("Failed to create config directory: {}", e))?;

    let log_path = config_dir
        .join("chrome-devtools-mcp.log")
        .to_string_lossy()
        .to_string();

    config_dir.push("mcp_servers.json");
    let config_path = config_dir.to_string_lossy().to_string();

    let chrome_devtools_server = build_chrome_devtools_server_config(
        quiet_mcp,
        headless,
        &log_path,
        cfg!(target_os = "windows"),
    );

    let config_content = serde_json::json!({
        "mcpServers": {
            "chrome-devtools": chrome_devtools_server
        }
    });

    let content_str = serde_json::to_string_pretty(&config_content).map_err(|e| e.to_string())?;

    std::fs::write(&config_path, content_str)
        .map_err(|e| format!("Failed to write mcp_servers.json: {}", e))?;

    Ok(config_path)
}

fn chrome_profile_path() -> Result<String, String> {
    // Under WSL the Windows-host Chrome cannot reliably open a profile that
    // lives on the WSL 9p mount (`\\wsl.localhost\...`): Windows file locking
    // (`LockFileEx`) and sandbox access grants fail there with
    // ERROR_INVALID_FUNCTION, which makes Chrome show a "profile error" dialog
    // on every launch. So under WSL we place the profile on the native Windows
    // filesystem and pass that path to `--user-data-dir`.
    #[cfg(target_os = "linux")]
    {
        if is_wsl() {
            return wsl_windows_profile_path();
        }
    }

    let mut profile_dir = home::home_dir().ok_or("Could not locate home directory")?;
    profile_dir.push(".config/ask-bridge/chrome-profile");
    std::fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("Failed to create chrome profile directory: {}", e))?;

    Ok(profile_dir.to_string_lossy().to_string())
}

/// Under WSL, returns the native Windows profile path under `%LOCALAPPDATA%`
/// (e.g. `C:\Users\<user>\AppData\Local\ask-bridge\chrome-profile`) and ensures
/// the directory exists via the `/mnt` mount so the Windows-host Chrome can use
/// it reliably.
#[cfg(target_os = "linux")]
fn wsl_windows_profile_path() -> Result<String, String> {
    wsl_windows_profile_path_named("chrome-profile")
}

#[cfg(target_os = "linux")]
fn wsl_windows_profile_path_named(profile_name: &str) -> Result<String, String> {
    let local_app_data = wsl_windows_local_app_data()?;

    let win_profile = format!(r"{}\ask-bridge\{}", local_app_data, profile_name);
    let mount_path = wslpath_to_linux(&win_profile)?;
    std::fs::create_dir_all(&mount_path)
        .map_err(|e| format!("Failed to create chrome profile directory: {}", e))?;

    Ok(win_profile)
}

/// Whether a configured browser path points at a Windows-host executable
/// (relevant under WSL, where its profile must live on the Windows fs).
fn is_windows_browser_path(browser_path: &str) -> bool {
    let normalized = browser_path.replace('\\', "/").to_ascii_lowercase();
    normalized.starts_with("/mnt/")
        || normalized.ends_with(".exe")
        || (normalized.len() > 2 && normalized.as_bytes()[1] == b':')
}

/// Resolves the profile directory for the effective browser settings:
/// an explicit profile directory wins; a custom browser gets its own
/// per-browser profile (`~/.config/ask-bridge/<browser>-profile`) so
/// different Chromium builds never share one profile (issue #36); otherwise
/// the historical default `chrome-profile` is used unchanged.
fn effective_chrome_profile_path(settings: &BrowserSettings) -> Result<String, String> {
    if let Some(dir) = &settings.profile_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("Failed to create browser profile directory {}: {}", dir, e))?;
        return Ok(dir.clone());
    }

    if let Some(browser_path) = &settings.browser_path {
        let profile_name = format!("{}-profile", browser_profile_stem(browser_path));

        #[cfg(target_os = "linux")]
        {
            if is_wsl() && is_windows_browser_path(browser_path) {
                return wsl_windows_profile_path_named(&profile_name);
            }
        }

        let mut profile_dir = home::home_dir().ok_or("Could not locate home directory")?;
        profile_dir.push(format!(".config/ask-bridge/{}", profile_name));
        std::fs::create_dir_all(&profile_dir)
            .map_err(|e| format!("Failed to create chrome profile directory: {}", e))?;
        return Ok(profile_dir.to_string_lossy().to_string());
    }

    chrome_profile_path()
}

/// Resolves the Windows `%LOCALAPPDATA%` directory from inside WSL as a native
/// Windows path (e.g. `C:\Users\<user>\AppData\Local`). Uses PowerShell with
/// the console output encoding forced to UTF-8: piping `cmd.exe /c echo`
/// through WSL interop emits the console OEM code page (e.g. CP950), which
/// mangles non-ASCII Windows user names into U+FFFD.
#[cfg(target_os = "linux")]
fn wsl_windows_local_app_data() -> Result<String, String> {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }; Write-Output $env:LOCALAPPDATA",
        ])
        .output()
        .map_err(|e| format!("Failed to query Windows LOCALAPPDATA: {}", e))?;
    if !output.status.success() {
        return Err("PowerShell failed to resolve Windows LOCALAPPDATA.".to_string());
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        return Err("Could not resolve Windows LOCALAPPDATA.".to_string());
    }
    Ok(value)
}

/// Converts a Windows path (e.g. `C:\Users\...`) to its WSL `/mnt` mount path
/// via `wslpath -u`.
#[cfg(target_os = "linux")]
fn wslpath_to_linux(win_path: &str) -> Result<PathBuf, String> {
    let output = Command::new("wslpath")
        .args(["-u", win_path])
        .output()
        .map_err(|e| format!("Failed to run wslpath: {}", e))?;
    if !output.status.success() {
        return Err(format!("wslpath failed to translate `{}`.", win_path));
    }
    let translated = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if translated.is_empty() {
        return Err(format!(
            "wslpath returned an empty path for `{}`.",
            win_path
        ));
    }
    Ok(PathBuf::from(translated))
}

fn chrome_pid_path() -> Result<PathBuf, String> {
    let mut path = home::home_dir().ok_or("Could not locate home directory")?;
    path.push(".config/ask-bridge/chrome.pid");
    Ok(path)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct ChromeProcessRecord {
    pid: u32,
    #[serde(default)]
    browser_id: Option<String>,
}

fn parse_chrome_process_record(content: &str) -> Option<ChromeProcessRecord> {
    serde_json::from_str(content).ok().or_else(|| {
        content
            .trim()
            .parse::<u32>()
            .ok()
            .map(|pid| ChromeProcessRecord {
                pid,
                browser_id: None,
            })
    })
}

fn write_chrome_process_record(record: &ChromeProcessRecord) -> Result<(), String> {
    let path = chrome_pid_path()?;
    let content = serde_json::to_string(record)
        .map_err(|e| format!("Failed to serialize Chrome process record: {}", e))?;
    std::fs::write(&path, content).map_err(|e| format!("Failed to write {}: {}", path.display(), e))
}

fn read_chrome_process_record() -> Option<ChromeProcessRecord> {
    let path = chrome_pid_path().ok()?;
    let content = std::fs::read_to_string(path).ok()?;
    parse_chrome_process_record(&content)
}

fn read_chrome_pid() -> Option<String> {
    read_chrome_process_record().map(|record| record.pid.to_string())
}

fn remove_chrome_pid_file() -> Result<(), String> {
    let path = chrome_pid_path()?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to remove {}: {}", path.display(), e)),
    }
}

fn browser_id_from_websocket_url(url: &str) -> Option<String> {
    const LOOPBACK_PREFIXES: &[&str] = &[
        "ws://127.0.0.1:9223/devtools/browser/",
        "ws://localhost:9223/devtools/browser/",
        "ws://[::1]:9223/devtools/browser/",
    ];
    let id = LOOPBACK_PREFIXES
        .iter()
        .find_map(|prefix| url.strip_prefix(prefix))?
        .trim();
    (!id.is_empty() && !id.contains(['/', '?', '#'])).then(|| id.to_string())
}

/// Extracts the `webSocketDebuggerUrl` from a CDP `/json/version` HTTP response.
fn websocket_url_from_version_response(response: &str) -> Option<String> {
    if !http_response_is_complete(response.as_bytes()) {
        return None;
    }
    let (headers, body) = response.split_once("\r\n\r\n")?;
    let status = headers.lines().next()?;
    let mut status_parts = status.split_whitespace();
    if !status_parts.next()?.starts_with("HTTP/") || status_parts.next()? != "200" {
        return None;
    }
    let body = body.trim();
    let version: Value = serde_json::from_str(body).ok()?;
    let websocket_url = version.get("webSocketDebuggerUrl")?.as_str()?;
    Some(websocket_url.to_string())
}

fn browser_id_from_version_response(response: &str) -> Option<String> {
    let websocket_url = websocket_url_from_version_response(response)?;
    browser_id_from_websocket_url(&websocket_url)
}

/// Returns true once a WebSocket upgrade response is complete: `101 Switching
/// Protocols` has no body, so the response ends at the header terminator.
fn websocket_handshake_is_complete(response: &[u8]) -> bool {
    response.windows(4).any(|window| window == b"\r\n\r\n")
}

fn http_response_is_complete(response: &[u8]) -> bool {
    let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let body_start = header_end + 4;
    let Ok(headers) = std::str::from_utf8(&response[..header_end]) else {
        return false;
    };
    let content_length = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())
            .flatten()
    });

    content_length
        .and_then(|content_length| body_start.checked_add(content_length))
        .map(|response_length| response.len() >= response_length)
        .unwrap_or(false)
}

fn fetch_cdp_version_response() -> Option<String> {
    const MAX_RESPONSE_SIZE: usize = 64 * 1024;
    const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);

    let mut stream = TcpStream::connect("127.0.0.1:9223").ok()?;
    let timeout = Some(Duration::from_millis(500));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    stream
        .write_all(
            b"GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:9223\r\nConnection: close\r\n\r\n",
        )
        .ok()?;

    let mut response = Vec::new();
    let mut buffer = [0_u8; 4096];
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            break;
        }
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(bytes_read) => {
                response
                    .len()
                    .checked_add(bytes_read)
                    .filter(|length| *length <= MAX_RESPONSE_SIZE)
                    .map(|_| ())?;
                response.extend_from_slice(&buffer[..bytes_read]);
                if http_response_is_complete(&response) {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => return None,
        }
    }

    if !http_response_is_complete(&response) {
        return None;
    }
    String::from_utf8(response).ok()
}

fn debug_browser_id() -> Option<String> {
    browser_id_from_version_response(&fetch_cdp_version_response()?)
}

/// Returns true iff a raw TCP connection to `127.0.0.1:9223` can be
/// established. Used under WSL to distinguish "Chrome is listening on the
/// Windows host and reachable" from "listening but unreachable": in WSL2's
/// default NAT networking mode the Linux-side localhost is NOT forwarded to
/// the Windows host (only the Windows→WSL direction is), so `netstat.exe`
/// reports a listener while every CDP connection fails.
#[cfg(target_os = "linux")]
fn debug_port_is_reachable() -> bool {
    TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], 9223)),
        Duration::from_millis(500),
    )
    .is_ok()
}

/// Error explaining that the WSL distro cannot reach the Windows-host debug
/// port, with actionable guidance (WSL2 default NAT networking).
#[cfg(target_os = "linux")]
fn wsl_loopback_unreachable_error() -> String {
    "Chrome is listening on port 9223 on the Windows host, but this WSL distro cannot reach it via 127.0.0.1. \
     WSL2's default NAT networking does not forward Linux-side localhost to the Windows host. \
     Enable mirrored networking by adding `networkingMode=mirrored` under `[wsl2]` in `%UserProfile%\\.wslconfig` on Windows, then run `wsl --shutdown` and retry."
        .to_string()
}

/// Returns the browser `webSocketDebuggerUrl` from `GET /json/version`.
fn debug_websocket_url() -> Option<String> {
    websocket_url_from_version_response(&fetch_cdp_version_response()?)
}

/// Sends a CDP `Browser.close` to the browser on the debug port 9223, requesting
/// a graceful shutdown so Chrome can flush its profile (leaving
/// `exit_type: "Normal"`). Implemented with a minimal raw WebSocket client over
/// `std::net::TcpStream` so no extra dependency is needed for a one-shot close.
fn cdp_browser_close() -> Result<(), String> {
    const HOST: &str = "127.0.0.1";
    const PORT: u16 = 9223;

    let url = debug_websocket_url()
        .ok_or_else(|| "無法取得 CDP browser WebSocket 位址（/json/version）".to_string())?;
    let parsed = Url::parse(&url).map_err(|e| format!("無法解析 CDP WebSocket 位址：{e}"))?;
    let path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let path_and_query = parsed
        .query()
        .map(|q| format!("{path}?{q}"))
        .unwrap_or_else(|| path.to_string());

    let mut stream =
        TcpStream::connect((HOST, PORT)).map_err(|e| format!("無法連線到 CDP WebSocket：{e}"))?;
    let timeout = Some(Duration::from_secs(3));
    stream
        .set_read_timeout(timeout)
        .and_then(|_| stream.set_write_timeout(timeout))
        .map_err(|e| format!("設定 CDP socket 逾時失敗：{e}"))?;

    // RFC 6455 sample key — fine for a one-shot local close.
    let key = "dGhlIHNhbXBsZSBub25jZQ==";
    let request = format!(
        "GET {path_and_query} HTTP/1.1\r\n\
         Host: {HOST}:{PORT}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("發送 WebSocket 握手失敗：{e}"))?;

    let mut buffer = [0_u8; 4096];
    let mut handshake = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    // A `101 Switching Protocols` response has no body, so the handshake is
    // complete at the header terminator. `http_response_is_complete` would wait
    // for a `Content-Length` header that 101 responses never carry, stalling
    // every close on the 3-second read timeout.
    while !websocket_handshake_is_complete(&handshake) && Instant::now() < deadline {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => handshake.extend_from_slice(&buffer[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(format!("讀取 WebSocket 握手回應失敗：{e}")),
        }
    }
    let handshake = String::from_utf8_lossy(&handshake);
    let status_line = handshake.lines().next().unwrap_or("");
    if !status_line.contains(" 101 ") {
        return Err(format!("WebSocket 握手失敗：{status_line}"));
    }

    // Send one masked text frame: {"id":1,"method":"Browser.close"} (payload < 126).
    let payload = br#"{"id":1,"method":"Browser.close"}"#;
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = Vec::with_capacity(2 + mask.len() + payload.len());
    frame.push(0x81); // FIN + text opcode
    frame.push(0x80 | payload.len() as u8); // masked + length
    frame.extend_from_slice(&mask);
    for (i, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[i % mask.len()]);
    }
    stream
        .write_all(&frame)
        .map_err(|e| format!("發送 Browser.close 失敗：{e}"))?;

    // Drain any response ({...}) before the browser closes the connection.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut drain = [0_u8; 1024];
    let _ = stream.read(&mut drain);

    Ok(())
}

fn build_chrome_process_record(
    listener_pids: &[String],
    browser_id: Option<&str>,
) -> Option<ChromeProcessRecord> {
    if listener_pids.len() != 1 {
        return None;
    }
    Some(ChromeProcessRecord {
        pid: listener_pids.first()?.parse::<u32>().ok()?,
        browser_id: Some(browser_id?.to_string()),
    })
}

#[cfg(any(target_os = "linux", test))]
const LINUX_CHROME_COMMANDS: &[&str] = &["google-chrome", "google-chrome-stable"];

#[cfg(any(target_os = "linux", test))]
fn first_existing_path(paths: &[&str]) -> Option<String> {
    paths
        .iter()
        .find(|path| Path::new(path).exists())
        .map(|path| (*path).to_string())
}

#[cfg(any(target_os = "linux", test))]
fn find_command_in_path(command: &str, path_env: Option<&std::ffi::OsStr>) -> Option<String> {
    let path_env = path_env?;

    std::env::split_paths(path_env)
        .map(|dir| dir.join(command))
        .find(|path| path.exists())
        .map(|path| path.to_string_lossy().to_string())
}

#[cfg(any(target_os = "linux", test))]
fn find_chrome_command_in_path(path_env: Option<&std::ffi::OsStr>) -> Option<String> {
    LINUX_CHROME_COMMANDS
        .iter()
        .find_map(|command| find_command_in_path(command, path_env))
}

#[cfg(any(target_os = "linux", test))]
fn find_linux_chrome_path(
    path_env: Option<&std::ffi::OsStr>,
    path_candidates: &[&str],
) -> Option<String> {
    find_chrome_command_in_path(path_env).or_else(|| first_existing_path(path_candidates))
}

/// Detects whether this Linux process is running inside WSL (Windows Subsystem
/// for Linux). WSL exposes a Windows interop binfmt_misc entry and a
/// "microsoft"-tagged kernel release, both of which can be probed at runtime.
#[cfg(target_os = "linux")]
fn is_wsl() -> bool {
    if std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists() {
        return true;
    }
    std::fs::read_to_string("/proc/version")
        .map(|content| content.to_ascii_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

/// Candidate paths for the Windows-host Google Chrome executable, reachable
/// from inside WSL via `/mnt/c`. Mirrors the standard Windows search order in
/// `find_chrome_path` (Program Files, Program Files (x86), LocalAppData).
/// `local_app_data_mount` is the WSL mount of the Windows `%LOCALAPPDATA%`
/// directory (e.g. `/mnt/c/Users/<windows-user>/AppData/Local`); it must be
/// resolved from Windows because the WSL `$USER` name can differ from the
/// Windows account name.
#[cfg(any(target_os = "linux", test))]
fn wsl_chrome_candidates(local_app_data_mount: &str) -> Vec<String> {
    let mut candidates = vec![
        "/mnt/c/Program Files/Google/Chrome/Application/chrome.exe".to_string(),
        "/mnt/c/Program Files (x86)/Google/Chrome/Application/chrome.exe".to_string(),
    ];
    if !local_app_data_mount.is_empty() {
        candidates.push(format!(
            "{}/Google/Chrome/Application/chrome.exe",
            local_app_data_mount.trim_end_matches('/')
        ));
    }
    candidates
}

fn find_chrome_path() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        // 1. Program Files
        if let Ok(pf) = std::env::var("ProgramFiles") {
            let path = format!(r"{}\Google\Chrome\Application\chrome.exe", pf);
            if std::path::Path::new(&path).exists() {
                return Ok(path);
            }
        } else {
            let path = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
            if std::path::Path::new(path).exists() {
                return Ok(path.to_string());
            }
        }

        // 2. Program Files (x86)
        if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
            let path = format!(r"{}\Google\Chrome\Application\chrome.exe", pf86);
            if std::path::Path::new(&path).exists() {
                return Ok(path);
            }
        } else {
            let path = r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe";
            if std::path::Path::new(path).exists() {
                return Ok(path.to_string());
            }
        }

        // 3. LocalAppData
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let path = format!(r"{}\Google\Chrome\Application\chrome.exe", local_app_data);
            if std::path::Path::new(&path).exists() {
                return Ok(path);
            }
        }

        Err("Google Chrome was not found in standard Windows installation paths. Please install Google Chrome.".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        let path = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        if std::path::Path::new(path).exists() {
            Ok(path.to_string())
        } else {
            Err("Google Chrome not found at /Applications/Google Chrome.app".to_string())
        }
    }

    #[cfg(target_os = "linux")]
    {
        if is_wsl() {
            let local_app_data_mount = wsl_windows_local_app_data()
                .ok()
                .and_then(|win_path| wslpath_to_linux(&win_path).ok())
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default();
            for candidate in wsl_chrome_candidates(&local_app_data_mount) {
                if std::path::Path::new(&candidate).exists() {
                    return Ok(candidate);
                }
            }
            return Err("Google Chrome was not found in WSL host paths (/mnt/c). Please install Google Chrome on the Windows host.".to_string());
        }

        const LINUX_CHROME_PATHS: &[&str] = &[
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/local/bin/google-chrome",
            "/usr/local/bin/google-chrome-stable",
            "/opt/google/chrome/google-chrome",
        ];

        let path_env = std::env::var_os("PATH");
        find_linux_chrome_path(path_env.as_deref(), LINUX_CHROME_PATHS).ok_or_else(|| {
            "Google Chrome was not found in PATH or standard Linux installation paths. Please install Google Chrome or add google-chrome to PATH.".to_string()
        })
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err("Google Chrome auto-detection is not supported on this operating system. Please use macOS, Windows, or Linux.".to_string())
    }
}

fn start_chrome_if_needed(
    settings: &BrowserSettings,
    headless: bool,
    restart_background: bool,
    verbose: bool,
) -> Result<(), String> {
    // A configured browser path that does not exist is a hard error, even if
    // an instance is already running: never silently fall back to Chrome.
    if let Some(path) = &settings.browser_path {
        validate_configured_browser_path(path)?;
    }
    let profile_path = effective_chrome_profile_path(settings)?;
    // The effective profile path is also the `--user-data-dir` launch value:
    // under WSL both the default and per-browser profile resolvers already
    // return native Windows paths, which the Windows-host browser requires
    // (a Linux path would fail with exit code 21).
    let launch_arg = profile_path.clone();

    // A background instance keeps its window off-screen, so reusing it for
    // `login` would leave the user with nothing to see. Restart it gracefully
    // in visible mode instead.
    if restart_background
        && !headless
        && debug_port_is_listening()
        && is_debug_chrome_background(&launch_arg)
    {
        if verbose {
            println!("Restarting background ask-bridge Chrome in visible mode...");
        }
        close_ask_chrome_on_debug_port(&launch_arg)?;
    }

    if debug_port_is_listening() {
        // Under WSL, a listener visible to netstat.exe that cannot be reached
        // from the Linux side means WSL2 NAT networking: no CDP call can ever
        // succeed, so fail fast with actionable guidance instead of
        // misreporting the listener as a non-ask Chrome.
        #[cfg(target_os = "linux")]
        {
            if is_wsl() && !debug_port_is_reachable() {
                return Err(wsl_loopback_unreachable_error());
            }
        }

        let snapshot = inspect_chrome_debug_port(&launch_arg);
        if debug_listener_scope_is_unambiguous(&snapshot.listener_pids)
            && chrome_record_matches_current(
                snapshot.record.as_ref(),
                snapshot.browser_id.as_deref(),
                &snapshot.listener_pids,
            )
        {
            if headless {
                // Force hide any existing background Chrome PIDs asynchronously just in case they are currently visible
                #[cfg(target_os = "macos")]
                {
                    let pids = snapshot.ask_pids.clone();
                    thread::spawn(move || {
                        for pid_str in pids {
                            if let Ok(pid) = pid_str.parse::<u32>() {
                                let script = format!(
                                    "tell application \"System Events\" to set visible of first application process whose unix id is {} to false",
                                    pid
                                );
                                let _ = Command::new("osascript").arg("-e").arg(&script).status();
                            }
                        }
                    });
                }
            }
            if verbose && headless && !is_debug_chrome_background(&launch_arg) {
                println!(
                    "Reusing existing ask-bridge Chrome on port 9223. Run `ask-bridge close` if you want to restart it in background mode."
                );
            }
            return Ok(());
        }

        if debug_listener_scope_is_unambiguous(&snapshot.listener_pids)
            && !snapshot.ask_pids.is_empty()
            && build_chrome_process_record(&snapshot.listener_pids, snapshot.browser_id.as_deref())
                .is_some()
        {
            if let Some(record) =
                build_chrome_process_record(&snapshot.listener_pids, snapshot.browser_id.as_deref())
            {
                write_chrome_process_record(&record).map_err(|error| {
                    format!("Failed to update Chrome process record: {}", error)
                })?;
            }
            if verbose {
                println!("Reusing the existing ask-bridge Chrome on port 9223.");
            }
            return Ok(());
        }

        return Err(
            "Port 9223 is already used by a non-ask Chrome process. Stop it or use a different debugging port."
                .to_string(),
        );
    }

    if verbose {
        println!(
            "Chrome is not running on port 9223. Starting Chrome with remote debugging (headless: {})...",
            headless
        );
    }

    let chrome_path = resolve_browser_path(settings)?;
    let _ = remove_chrome_pid_file();

    let mut cmd = Command::new(&chrome_path);
    cmd.arg("--remote-debugging-port=9223")
        .arg(format!("--user-data-dir={}", launch_arg))
        .arg(ASK_BRIDGE_CHROME_MARKER)
        .arg("--no-first-run")
        .arg("--no-default-browser-check");

    #[cfg(target_os = "windows")]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    if headless {
        cmd.arg("--ask-bridge-background")
            .arg("--disable-blink-features=AutomationControlled")
            .arg("--window-size=1440,1200")
            .arg("--window-position=-2000,-2000");
    }

    let child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to start browser ({}): {}", chrome_path, e))?;

    let child_pid = child.id();

    if verbose {
        println!(
            "Started ask-bridge Chrome PID {} with profile {}.",
            child_pid, profile_path
        );
    }

    if headless {
        #[cfg(target_os = "macos")]
        {
            let pid = child.id();
            thread::spawn(move || {
                // Rapidly set visibility to false during startup to prevent window from flashing or drawing
                for _ in 0..40 {
                    let script = format!(
                        "tell application \"System Events\" to try\nset visible of first application process whose unix id is {} to false\nend try",
                        pid
                    );
                    let _ = Command::new("osascript").arg("-e").arg(&script).status();
                    thread::sleep(Duration::from_millis(50));
                }
            });
        }
    }

    let _ = child; // Avoid unused variable warning on non-macOS platforms

    // Wait for Chrome to listen and prove that the listener belongs to this launch.
    let startup_deadline = Instant::now() + Duration::from_secs(15);
    let mut last_identity_error = None;
    #[cfg(target_os = "linux")]
    let mut wsl_unreachable_probes = 0_u32;
    while Instant::now() < startup_deadline {
        if debug_port_is_listening() {
            // WSL2 NAT networking: the host Chrome is listening but the Linux
            // side cannot reach it, so CDP identity can never come up. After a
            // few consecutive failed probes (tolerating relay startup lag),
            // stop early and kill the freshly launched host Chrome so it is
            // not orphaned.
            #[cfg(target_os = "linux")]
            {
                if is_wsl() {
                    if debug_port_is_reachable() {
                        wsl_unreachable_probes = 0;
                    } else {
                        wsl_unreachable_probes += 1;
                        if wsl_unreachable_probes >= 5 {
                            let snapshot = inspect_chrome_debug_port(&launch_arg);
                            for pid in &snapshot.ask_pids {
                                terminate_chrome_process(pid);
                            }
                            let _ = remove_chrome_pid_file();
                            return Err(wsl_loopback_unreachable_error());
                        }
                    }
                }
            }

            let snapshot = inspect_chrome_debug_port(&launch_arg);
            if let Some(record) =
                build_chrome_process_record(&snapshot.listener_pids, snapshot.browser_id.as_deref())
            {
                if let Err(error) = write_chrome_process_record(&record) {
                    return Err(format!(
                        "Failed to record Chrome process identity: {}",
                        error
                    ));
                }
                if verbose && record.pid != child_pid {
                    println!(
                        "Recorded actual Chrome listener PID {} (launcher PID {}).",
                        record.pid, child_pid
                    );
                }
                if verbose {
                    println!("Chrome started and listening on port 9223.");
                }
                return Ok(());
            }
            last_identity_error = Some(
                "Chrome did not expose a valid CDP browser identity on port 9223.".to_string(),
            );
        }
        thread::sleep(Duration::from_millis(100));
    }

    let _ = remove_chrome_pid_file();
    match last_identity_error {
        Some(error) => Err(format!(
            "Failed to identify active Chrome listener: {}",
            error
        )),
        None => Err("Timed out waiting for Chrome to start on port 9223".to_string()),
    }
}

fn normalize_profile_match_text(value: &str) -> String {
    let normalized = value.replace('\\', "/").replace(['"', '\''], "");

    #[cfg(target_os = "windows")]
    {
        normalized.to_ascii_lowercase()
    }

    #[cfg(not(target_os = "windows"))]
    {
        normalized
    }
}

fn command_has_argument(command: &str, argument: &str) -> bool {
    command.match_indices(argument).any(|(start, matched)| {
        let before_is_boundary = start == 0
            || command[..start]
                .chars()
                .next_back()
                .map(char::is_whitespace)
                .unwrap_or(false);
        let end = start + matched.len();
        let after_is_boundary = end == command.len()
            || command[end..]
                .chars()
                .next()
                .map(char::is_whitespace)
                .unwrap_or(false);
        before_is_boundary && after_is_boundary
    })
}

fn command_uses_profile(command: &str, profile_path: &str) -> bool {
    let command = normalize_profile_match_text(command);
    let profile_path = normalize_profile_match_text(profile_path);

    command_has_argument(&command, &format!("--user-data-dir={}", profile_path))
        || command_has_argument(&command, &format!("--user-data-dir {}", profile_path))
}

fn command_identifies_ask_chrome(command: &str, profile_path: &str) -> bool {
    command_uses_profile(command, profile_path)
        || command_has_argument(command, ASK_BRIDGE_CHROME_MARKER)
}

fn find_ask_chrome_owner_pid_with<C, P>(
    listener_pid: &str,
    profile_path: &str,
    mut command_for: C,
    mut parent_for: P,
) -> Option<String>
where
    C: FnMut(&str) -> Option<String>,
    P: FnMut(&str) -> Option<String>,
{
    let mut current_pid = listener_pid.to_string();

    for _ in 0..16 {
        if command_for(&current_pid)
            .map(|command| command_identifies_ask_chrome(&command, profile_path))
            .unwrap_or(false)
        {
            return Some(current_pid);
        }

        let parent_pid = parent_for(&current_pid)?;
        if parent_pid.is_empty() || parent_pid == "0" || parent_pid == current_pid {
            return None;
        }
        current_pid = parent_pid;
    }

    None
}

fn chrome_record_matches_browser(record: &ChromeProcessRecord, browser_id: Option<&str>) -> bool {
    matches!(
        (record.browser_id.as_deref(), browser_id),
        (Some(recorded_id), Some(current_id)) if recorded_id == current_id
    )
}

fn chrome_record_matches_current(
    record: Option<&ChromeProcessRecord>,
    browser_id: Option<&str>,
    listener_pids: &[String],
) -> bool {
    record.is_some_and(|record| chrome_record_matches_browser(record, browser_id))
        && listener_pids.len() == 1
}

fn find_ask_chrome_owner_pids_with<C, P>(
    listener_pids: &[String],
    profile_path: &str,
    mut command_for: C,
    mut parent_for: P,
) -> Vec<String>
where
    C: FnMut(&str) -> Option<String>,
    P: FnMut(&str) -> Option<String>,
{
    let mut ask_pids = Vec::new();
    for listener_pid in listener_pids {
        let ask_pid = find_ask_chrome_owner_pid_with(
            listener_pid,
            profile_path,
            &mut command_for,
            &mut parent_for,
        );

        if let Some(ask_pid) = ask_pid
            && !ask_pids.contains(&ask_pid)
        {
            ask_pids.push(ask_pid);
        }
    }
    ask_pids
}

struct ChromeDebugSnapshot {
    listener_pids: Vec<String>,
    record: Option<ChromeProcessRecord>,
    browser_id: Option<String>,
    ask_pids: Vec<String>,
}

fn debug_listener_scope_is_unambiguous(listener_pids: &[String]) -> bool {
    listener_pids.len() <= 1
}

fn inspect_chrome_debug_port(profile_path: &str) -> ChromeDebugSnapshot {
    let listener_pids = debug_port_listener_pids();
    let record = read_chrome_process_record();
    let browser_id = debug_browser_id();
    let ask_pids = find_ask_chrome_owner_pids_with(
        &listener_pids,
        profile_path,
        process_command,
        process_parent_pid,
    );
    ChromeDebugSnapshot {
        listener_pids,
        record,
        browser_id,
        ask_pids,
    }
}

fn ask_chrome_pids_on_debug_port(profile_path: &str) -> Vec<String> {
    inspect_chrome_debug_port(profile_path).ask_pids
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn parse_windows_netstat_listener_pids(output: &str, port: u16) -> Vec<String> {
    let mut pids = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5
            || !fields[0].eq_ignore_ascii_case("TCP")
            || !fields[3].eq_ignore_ascii_case("LISTENING")
            || fields[1]
                .rsplit_once(':')
                .and_then(|(_, port)| port.parse::<u16>().ok())
                != Some(port)
        {
            continue;
        }

        let pid = fields[4];
        if pid.chars().all(|character| character.is_ascii_digit())
            && !pids.iter().any(|existing| existing == pid)
        {
            pids.push(pid.to_string());
        }
    }
    pids
}

/// Returns true iff something is actually listening on the debug port 9223.
///
/// Uses the OS-native listener enumeration (`netstat`/`lsof`) instead of a raw
/// `TcpStream::connect`. Under WSL2 the localhost relay accepts connections on
/// the WSL side even when nothing is listening on the Windows host, so a raw
/// connect always "succeeds" and cannot be used as a liveness check.
fn debug_port_is_listening() -> bool {
    !debug_port_listener_pids().is_empty()
}

fn debug_port_listener_pids() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("netstat").args(["-ano", "-p", "tcp"]).output();

        match output {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                parse_windows_netstat_listener_pids(&stdout, 9223)
            }
            _ => Vec::new(),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "linux")]
        {
            if is_wsl() {
                // Inside WSL the Chrome we launch is the Windows-host executable,
                // whose listener lives in the Windows network stack; use netstat.exe.
                let output = Command::new("/mnt/c/Windows/System32/netstat.exe")
                    .args(["-ano", "-p", "tcp"])
                    .output();

                return match output {
                    Ok(output) if output.status.success() => {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        parse_windows_netstat_listener_pids(&stdout, 9223)
                    }
                    _ => Vec::new(),
                };
            }
        }

        let output = Command::new("lsof")
            .args(["-tiTCP:9223", "-sTCP:LISTEN"])
            .output();

        match output {
            Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn parse_wmic_column_value(output: &str) -> Option<String> {
    let mut non_empty_lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    non_empty_lines.next()?;
    non_empty_lines.next().map(str::to_string)
}

fn process_command(pid: &str) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        return windows_process_command(pid);
    }

    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "linux")]
        if is_wsl() {
            return windows_process_command(pid);
        }

        let output = Command::new("ps")
            .args(["-p", pid, "-o", "command="])
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

/// Reads the command line of a Windows process via `wmic`, falling back to
/// PowerShell `Get-CimInstance`. Used on native Windows and, inside WSL, to
/// inspect the Windows-host Chrome process. The `.exe` suffix is required so
/// WSL interop can resolve these via PATH.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn windows_process_command(pid: &str) -> Option<String> {
    let output = Command::new("wmic.exe")
        .args([
            "process",
            "where",
            &format!("processid={}", pid),
            "get",
            "commandline",
        ])
        .output();

    if let Ok(out) = output
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(command) = parse_wmic_column_value(&stdout) {
            return Some(command);
        }
    }

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "(Get-CimInstance Win32_Process -Filter 'ProcessId = {}').CommandLine",
                pid
            ),
        ])
        .output();

    if let Ok(out) = output
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !stdout.is_empty() {
            return Some(stdout);
        }
    }

    None
}

fn process_parent_pid(pid: &str) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        return windows_process_parent_pid(pid);
    }

    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "linux")]
        if is_wsl() {
            return windows_process_parent_pid(pid);
        }

        let output = Command::new("ps")
            .args(["-p", pid, "-o", "ppid="])
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let parent_pid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if parent_pid.is_empty() {
            None
        } else {
            Some(parent_pid)
        }
    }
}

/// Reads the parent PID of a Windows process via `wmic`, falling back to
/// PowerShell `Get-CimInstance`. Used on native Windows and, inside WSL, to
/// trace the Windows-host Chrome process chain.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn windows_process_parent_pid(pid: &str) -> Option<String> {
    let output = Command::new("wmic.exe")
        .args([
            "process",
            "where",
            &format!("processid={}", pid),
            "get",
            "parentprocessid",
        ])
        .output();

    if let Ok(out) = output
        && out.status.success()
        && let Some(parent_pid) = parse_wmic_column_value(&String::from_utf8_lossy(&out.stdout))
    {
        return Some(parent_pid);
    }

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "(Get-CimInstance Win32_Process -Filter 'ProcessId = {}').ParentProcessId",
                pid
            ),
        ])
        .output();

    if let Ok(out) = output
        && out.status.success()
    {
        let parent_pid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !parent_pid.is_empty() {
            return Some(parent_pid);
        }
    }

    None
}

fn is_debug_chrome_background(profile_path: &str) -> bool {
    ask_chrome_pids_on_debug_port(profile_path)
        .iter()
        .any(|pid| {
            process_command(pid)
                .map(|cmd| cmd.contains("--ask-bridge-background"))
                .unwrap_or(false)
        })
}

fn close_ask_chrome_on_debug_port(profile_path: &str) -> Result<bool, String> {
    let snapshot = inspect_chrome_debug_port(profile_path);
    if snapshot.listener_pids.is_empty() {
        if debug_port_is_listening() {
            return Err(
                "Port 9223 is active, but ask-bridge could not identify its listener process. No process was closed."
                    .to_string(),
            );
        }
        if let Err(_error) = remove_chrome_pid_file() {
            // ignore cleanup failure when port is already closed
        }
        return Ok(false);
    }
    if !debug_listener_scope_is_unambiguous(&snapshot.listener_pids) {
        return Err(
            "Multiple processes are listening on port 9223, so ask-bridge cannot safely determine which process to close. No process was closed."
                .to_string(),
        );
    }

    if snapshot.ask_pids.is_empty() {
        return Err(
            "Port 9223 is already used by a non-ask Chrome process. Stop it or use a different debugging port."
                .to_string(),
        );
    }

    // Under WSL2 NAT networking the Linux side cannot reach the host's debug
    // port, so the graceful CDP close can never succeed; skip straight to the
    // force-kill fallback instead of waiting out the CDP timeouts.
    #[cfg(target_os = "linux")]
    {
        if is_wsl() && !debug_port_is_reachable() {
            for pid in &snapshot.ask_pids {
                terminate_chrome_process(pid);
            }
            if wait_for_debug_port_free(Duration::from_millis(3000)) {
                let _ = remove_chrome_pid_file();
                return Ok(true);
            }
            return Err("Timed out waiting for existing ask-bridge Chrome to stop".to_string());
        }
    }

    // Terminate the ask-bridge Chrome. Prefer a graceful shutdown so Chrome can
    // flush its profile; a forced kill leaves the profile in an unclean state,
    // which surfaces as Chrome's "restore pages?" prompt and "profile error"
    // dialog on the next launch. Graceful close is done via CDP `Browser.close`
    // (a bare `taskkill` without `/F` cannot deliver WM_CLOSE to a WSL-interop
    // Chrome, so it falls through to force-kill and dirties the profile).
    // Only force-kill if the graceful close does not release the debug port.
    let _ = cdp_browser_close();
    if wait_for_debug_port_free(Duration::from_millis(5000)) {
        let _ = remove_chrome_pid_file();
        return Ok(true);
    }
    for pid in &snapshot.ask_pids {
        terminate_chrome_process(pid);
    }
    if wait_for_debug_port_free(Duration::from_millis(3000)) {
        let _ = remove_chrome_pid_file();
        return Ok(true);
    }

    Err("Timed out waiting for existing ask-bridge Chrome to stop".to_string())
}

/// Force-kills a Windows-host Chrome process tree (native Windows or WSL
/// interop). Graceful shutdown is handled separately via CDP `Browser.close`;
/// this is only the fallback when the graceful close does not release the port.
fn terminate_chrome_process(pid: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", pid, "/T", "/F"])
            .status();
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "linux")]
        {
            if is_wsl() {
                // The Chrome process is a Windows-host process; use taskkill.exe.
                let _ = Command::new("/mnt/c/Windows/System32/taskkill.exe")
                    .args(["/PID", pid, "/T", "/F"])
                    .status();
                return;
            }
        }

        let _ = Command::new("kill").args(["-TERM", pid]).status();
    }
}

/// Waits up to `timeout` for nothing to be listening on the debug port 9223.
fn wait_for_debug_port_free(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !debug_port_is_listening() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

static FORWARD_MCP_STDERR: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Debug, Deserialize)]
struct McpConfigFile {
    #[serde(rename = "mcpServers")]
    mcp_servers: HashMap<String, StdioServerConfig>,
}

#[derive(Clone, Debug, Deserialize)]
struct StdioServerConfig {
    command: String,
    args: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
    cwd: Option<String>,
}

fn load_chrome_devtools_config(config_path: &str) -> Result<StdioServerConfig, String> {
    let content = std::fs::read_to_string(config_path)
        .map_err(|e| format!("Failed to read MCP config from {}: {}", config_path, e))?;
    let parsed: McpConfigFile = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse MCP config from {}: {}", config_path, e))?;
    parsed
        .mcp_servers
        .get("chrome-devtools")
        .cloned()
        .ok_or_else(|| "Missing chrome-devtools MCP server config".to_string())
}

fn is_noisy_mcp_log(line: &str) -> bool {
    line.contains("No handler registered for issue code")
}

type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

#[derive(Clone)]
struct McpStdioClient {
    stdin_tx: tokio::sync::mpsc::Sender<String>,
    pending_requests: PendingRequests,
    next_id: Arc<AtomicU64>,
    child: Arc<Mutex<Option<tokio::process::Child>>>,
}

impl McpStdioClient {
    async fn connect(config: &StdioServerConfig) -> Result<Self, String> {
        let mut cmd = tokio::process::Command::new(&config.command);
        if let Some(ref args) = config.args {
            cmd.args(args);
        }

        let mut merged_env = HashMap::new();
        for (k, v) in std::env::vars() {
            merged_env.insert(k, v);
        }
        if let Some(ref env) = config.env {
            for (k, v) in env {
                merged_env.insert(k.clone(), v.clone());
            }
        }
        cmd.envs(merged_env);

        if let Some(ref cwd) = config.cwd {
            cmd.current_dir(cwd);
        }

        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn chrome-devtools MCP process: {}", e))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to open MCP process stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to open MCP process stdout".to_string())?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Failed to open MCP process stderr".to_string())?;

        let pending_requests: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let last_stderr_lines = Arc::new(Mutex::new(std::collections::VecDeque::new()));

        let last_stderr_lines_clone = Arc::clone(&last_stderr_lines);
        tokio::spawn(async move {
            let mut reader = BufReader::new(&mut stderr);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line).await {
                if n == 0 {
                    break;
                }
                let trimmed = line.trim_end();
                if FORWARD_MCP_STDERR.load(Ordering::Relaxed) && !is_noisy_mcp_log(trimmed) {
                    eprint!("[chrome-devtools] {}", line);
                }
                {
                    let mut lines = last_stderr_lines_clone.lock().await;
                    lines.push_back(trimmed.to_string());
                    if lines.len() > 10 {
                        lines.pop_front();
                    }
                }
                line.clear();
            }
        });

        let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<String>(100);
        let mut stdin_writer = stdin;
        tokio::spawn(async move {
            while let Some(msg) = stdin_rx.recv().await {
                if stdin_writer.write_all(msg.as_bytes()).await.is_err() {
                    break;
                }
                if stdin_writer.write_all(b"\n").await.is_err() {
                    break;
                }
                if stdin_writer.flush().await.is_err() {
                    break;
                }
            }
        });

        let pending_requests_reader = Arc::clone(&pending_requests);
        let last_stderr_lines_stdout = Arc::clone(&last_stderr_lines);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line).await {
                if n == 0 {
                    break;
                }
                let line_trimmed = line.trim();
                if line_trimmed.is_empty() {
                    line.clear();
                    continue;
                }

                if let Ok(val) = serde_json::from_str::<Value>(line_trimmed) {
                    if let Some(id_val) = val.get("id") {
                        if let Some(id_u64) = id_val.as_u64() {
                            let mut reqs = pending_requests_reader.lock().await;
                            if let Some(tx) = reqs.remove(&id_u64) {
                                if let Some(error) = val.get("error") {
                                    let msg = error
                                        .get("message")
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("Unknown error");
                                    let _ = tx.send(Err(msg.to_string()));
                                } else {
                                    let result_val =
                                        val.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = tx.send(Ok(result_val));
                                }
                            }
                        }
                    }
                }
                line.clear();
            }

            let last_stderr = {
                let lines = last_stderr_lines_stdout.lock().await;
                if lines.is_empty() {
                    "No stderr output available.".to_string()
                } else {
                    lines.iter().cloned().collect::<Vec<_>>().join("\n")
                }
            };
            let err_msg = format!(
                "Server process exited unexpectedly. Last stderr:\n{}",
                last_stderr
            );
            let mut reqs = pending_requests_reader.lock().await;
            for (_, tx) in reqs.drain() {
                let _ = tx.send(Err(err_msg.clone()));
            }
        });

        let client = McpStdioClient {
            stdin_tx,
            pending_requests,
            next_id: Arc::new(AtomicU64::new(1)),
            child: Arc::new(Mutex::new(Some(child))),
        };

        let mut params = serde_json::Map::new();
        params.insert(
            "protocolVersion".to_string(),
            serde_json::json!("2024-11-05"),
        );
        params.insert("capabilities".to_string(), serde_json::json!({}));
        let mut client_info = serde_json::Map::new();
        client_info.insert("name".to_string(), serde_json::json!("ask-bridge"));
        client_info.insert(
            "version".to_string(),
            serde_json::json!(env!("CARGO_PKG_VERSION")),
        );
        params.insert("clientInfo".to_string(), Value::Object(client_info));

        let _ = client.request("initialize", Value::Object(params)).await?;

        client
            .notify("notifications/initialized", serde_json::json!({}))
            .await?;

        Ok(client)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut req = serde_json::Map::new();
        req.insert("jsonrpc".to_string(), serde_json::json!("2.0"));
        req.insert("id".to_string(), serde_json::json!(id));
        req.insert("method".to_string(), serde_json::json!(method));
        req.insert("params".to_string(), params);

        let (tx, rx) = oneshot::channel();
        {
            let mut reqs = self.pending_requests.lock().await;
            reqs.insert(id, tx);
        }

        let serialized = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        if self.stdin_tx.send(serialized).await.is_err() {
            let mut reqs = self.pending_requests.lock().await;
            reqs.remove(&id);
            return Err("Failed to send request to process stdin".to_string());
        }

        match rx.await {
            Ok(Ok(res)) => Ok(res),
            Ok(Err(err)) => Err(format!("Tool \"{}\" execution failed: {}", method, err)),
            Err(_) => Err("Stdio response receiver canceled".to_string()),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let mut req = serde_json::Map::new();
        req.insert("jsonrpc".to_string(), serde_json::json!("2.0"));
        req.insert("method".to_string(), serde_json::json!(method));
        req.insert("params".to_string(), params);

        let serialized = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        if self.stdin_tx.send(serialized).await.is_err() {
            return Err("Failed to send notification to process stdin".to_string());
        }
        Ok(())
    }

    async fn call_tool(&self, tool_name: &str, args: Value) -> Result<Value, String> {
        let mut params = serde_json::Map::new();
        params.insert("name".to_string(), serde_json::json!(tool_name));
        params.insert("arguments".to_string(), args);

        self.request("tools/call", Value::Object(params)).await
    }

    async fn close(&self) -> Result<(), String> {
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            let _ = child.kill().await;
        }
        Ok(())
    }
}

/// One MCP session per run: a single long-lived chrome-devtools-mcp child plus
/// the tokio runtime that drives its background reader tasks.
///
/// Reusing one connection removes the re-spawn churn; `MCP_CALL_TIMEOUT` turns
/// any remaining stall into a loud, bounded error (see `mcp_error_is_transport`
/// for why the failed call is not replayed).
struct McpSession {
    client: McpStdioClient,
    runtime: tokio::runtime::Runtime,
    config_path: String,
}

static MCP_SESSION: std::sync::Mutex<Option<McpSession>> = std::sync::Mutex::new(None);

const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(90);
const MCP_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

fn mcp_session_connect(config_path: &str) -> Result<McpSession, String> {
    let server_config = load_chrome_devtools_config(config_path)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to create async runtime for MCP session: {}", e))?;
    let client = runtime.block_on(async {
        let connect_future = McpStdioClient::connect(&server_config);
        match tokio::time::timeout(MCP_CONNECT_TIMEOUT, connect_future).await {
            Err(_) => Err(format!(
                "Failed to start chrome-devtools MCP server: timed out after {}s",
                MCP_CONNECT_TIMEOUT.as_secs()
            )),
            Ok(result) => {
                result.map_err(|e| format!("Failed to start chrome-devtools MCP server: {}", e))
            }
        }
    })?;
    Ok(McpSession {
        client,
        runtime,
        config_path: config_path.to_string(),
    })
}

fn mcp_session_reset(slot: &mut Option<McpSession>) {
    if let Some(session) = slot.take() {
        let McpSession {
            client, runtime, ..
        } = session;
        let _ = runtime
            .block_on(async { tokio::time::timeout(MCP_CLOSE_TIMEOUT, client.close()).await });
    }
}

fn mcp_session_call(
    slot: &mut Option<McpSession>,
    config_path: &str,
    tool: &str,
    args: Value,
) -> Result<Value, String> {
    let needs_connect = slot
        .as_ref()
        .map(|session| session.config_path != config_path)
        .unwrap_or(true);
    if needs_connect {
        mcp_session_reset(slot);
        *slot = Some(mcp_session_connect(config_path)?);
    }
    let session = slot.as_ref().expect("session connected above");
    session.runtime.block_on(async {
        match tokio::time::timeout(MCP_CALL_TIMEOUT, session.client.call_tool(tool, args)).await {
            Err(_) => Err(format!(
                "MCP tool '{}' timed out after {}s",
                tool,
                MCP_CALL_TIMEOUT.as_secs()
            )),
            Ok(result) => result.map_err(|e| format!("MCP tool call failed: {}", e)),
        }
    })
}

/// Errors that mean the MCP transport itself is dead or wedged: our own
/// timeouts, or transport-level failures (dead child / closed pipes).
/// These earn a session reset so the next command starts clean. The failed
/// call is deliberately NOT replayed: a timed-out request may already have
/// executed in the browser (replaying a submit would double-post), and a fresh
/// chrome-devtools-mcp child forgets the selected page (a replay could act on
/// the wrong tab). Application-level tool errors (e.g. a JS exception from
/// evaluate_script) propagate unchanged.
fn mcp_error_is_transport(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("timed out")
        || lower.contains("failed to send request to process stdin")
        || lower.contains("server process exited unexpectedly")
        || lower.contains("stdio response receiver canceled")
        || lower.contains("failed to start chrome-devtools mcp server")
}

fn call_mcp_tool(config_path: &str, tool: &str, args: Value) -> Result<Value, String> {
    let mut slot = MCP_SESSION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match mcp_session_call(&mut slot, config_path, tool, args) {
        Ok(value) => Ok(value),
        Err(error) => {
            if mcp_error_is_transport(&error) {
                mcp_session_reset(&mut slot);
                return Err(format!(
                    "{} (MCP session was reset; re-run the command)",
                    error
                ));
            }
            Err(error)
        }
    }
}

fn parse_pages(text: &str) -> Vec<Page> {
    let mut pages = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("##") {
            continue;
        }
        if let Some((id_str, rest)) = line.split_once(':') {
            let id = match id_str.trim().parse::<usize>() {
                Ok(id) => id,
                Err(_) => continue,
            };
            let mut rest = rest.trim();

            // chrome-devtools-mcp 可能在行尾附加 ` isolatedContext=<name>`。
            if let Some(pos) = rest.rfind(" isolatedContext=") {
                rest = rest[..pos].trim_end();
            }

            let (rest, selected) = match rest.strip_suffix("[selected]") {
                Some(prefix) => (prefix.trim_end(), true),
                None => (rest, false),
            };

            let url = extract_page_url(rest);
            pages.push(Page { id, url, selected });
        }
    }
    pages
}

/// 從 list_pages 的頁面欄位取出 URL。
///
/// chrome-devtools-mcp 1.5.0 起，有標題的頁面會輸出 `標題 (URL)`，
/// 無標題時僅輸出 `URL`。標題與 URL 本身都可能包含括號，
/// 因此以最後一組 ` (` 分隔並驗證括號內是合法 URL。
fn extract_page_url(label: &str) -> String {
    if label.ends_with(')')
        && let Some(pos) = label.rfind(" (")
    {
        let candidate = &label[pos + 2..label.len() - 1];
        if Url::parse(candidate).is_ok() {
            return candidate.to_string();
        }
    }
    label.to_string()
}

fn parse_script_result(val: &Value) -> Result<Value, String> {
    let text = val
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| "Could not extract text field from evaluate_script result".to_string())?;

    let start_tag = "```json";

    if let Some(start_pos) = text.find(start_tag) {
        let json_start = start_pos + start_tag.len();
        let json_str = text[json_start..].trim_start();
        let mut values = serde_json::Deserializer::from_str(json_str).into_iter::<Value>();
        let parsed = values
            .next()
            .ok_or_else(|| "JSON parsing error: missing JSON value".to_string())?
            .map_err(|e| format!("JSON parsing error: {}", e))?;
        let remainder = json_str[values.byte_offset()..].trim_start();
        let after_fence = remainder
            .strip_prefix("```")
            .ok_or_else(|| "Could not find closing JSON fence in script result".to_string())?;
        if !matches!(after_fence.chars().next(), None | Some('\r') | Some('\n')) {
            return Err("Invalid closing JSON fence in script result".to_string());
        }
        return Ok(parsed);
    }

    Err("Could not find JSON fencing in script result".to_string())
}

fn tool_text(val: &Value) -> Result<String, String> {
    val.get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .map(|text| text.to_string())
        .ok_or_else(|| format!("Could not extract text field from tool result: {:?}", val))
}

fn take_snapshot_text(config_path: &str) -> Result<String, String> {
    let res = call_mcp_tool(config_path, "take_snapshot", serde_json::json!({}))?;
    tool_text(&res)
}

fn extract_snapshot_uid(line: &str) -> Option<String> {
    let marker_pos = line.find("uid=")?;
    let mut rest = line[marker_pos + 4..].trim_start();
    rest = rest.trim_start_matches(['"', '\'', '[']);
    let uid: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'' && *c != ']')
        .collect();
    if uid.is_empty() { None } else { Some(uid) }
}

fn find_snapshot_uid(snapshot: &str, include: &[&str], exclude: &[&str]) -> Option<String> {
    snapshot.lines().find_map(|line| {
        let lower = line.to_lowercase();
        let includes_all = include
            .iter()
            .all(|needle| lower.contains(&needle.to_lowercase()));
        let excludes_all = exclude
            .iter()
            .all(|needle| !lower.contains(&needle.to_lowercase()));
        if includes_all && excludes_all {
            extract_snapshot_uid(line)
        } else {
            None
        }
    })
}

fn is_glow_available() -> bool {
    Command::new("glow")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn render_markdown(markdown: &str, use_glow: bool) -> Result<(), String> {
    if markdown.is_empty() {
        return Ok(());
    }

    if use_glow {
        let glow = Command::new("glow")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn();

        if let Ok(mut child) = glow {
            let stdin_opt = child.stdin.take();
            if let Some(mut stdin) = stdin_opt {
                let _ = stdin.write_all(markdown.as_bytes()).map_err(|e| {
                    eprintln!("Failed to send Markdown content to glow: {}", e);
                });
            }

            match child.wait() {
                Ok(status) if status.success() => {
                    return Ok(());
                }
                Ok(status) => {
                    eprintln!("glow exited with status: {}", status);
                }
                Err(e) => {
                    eprintln!("Failed to wait for glow process: {}", e);
                }
            }
        }
    }

    print!("{}", markdown);
    io::stdout()
        .flush()
        .map_err(|e| format!("Failed to flush stdout: {}", e))?;

    Ok(())
}

fn validate_provider_feature_support(provider: Provider, cli: &Cli) -> Result<(), String> {
    if cli.session.is_some() && cli.command.is_some() {
        return Err(
            "--session is supported only for a prompt invocation, not with a subcommand"
                .to_string(),
        );
    }

    if provider == Provider::Gemini && !cli.images.is_empty() {
        return Err(
            "Gemini image attachments are not supported yet. Use --file for Gemini document attachments."
                .to_string(),
        );
    }

    if provider == Provider::Grok {
        if !cli.files.is_empty() {
            return Err("Grok file attachments are not supported yet".to_string());
        }
        if cli.image_output.is_some() {
            return Err("Grok generated image downloads are not supported yet".to_string());
        }
        if cli.temporary {
            return Err("Grok temporary chat is not supported yet".to_string());
        }
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn validates_chrome_devtools_mcp_node_versions() {
        for version in [
            "v20.19.0",
            "v20.20.1\r\n",
            "v22.12.0",
            "v22.15.1",
            "v23.0.0",
            "v24.4.1",
        ] {
            assert!(
                validate_node_version_output(version).is_ok(),
                "expected {version:?} to be supported"
            );
        }

        for version in ["v18.20.8", "v20.17.0", "v20.18.9", "v21.7.3", "v22.11.0"] {
            assert!(
                validate_node_version_output(version).is_err(),
                "expected {version:?} to be rejected"
            );
        }
    }

    #[test]
    fn reports_actionable_node_version_errors() {
        let unsupported = validate_node_version_output("v20.17.0").unwrap_err();
        assert!(unsupported.contains("v20.17.0"));
        assert!(unsupported.contains("^20.19.0"));
        assert!(unsupported.contains("reopen the terminal"));

        for output in ["", "20.19", "not-a-version", "v20.19.0.1"] {
            assert!(
                validate_node_version_output(output).is_err(),
                "expected {output:?} to be rejected"
            );
        }
    }

    #[test]
    fn pins_chrome_devtools_mcp_version() {
        // `@latest` makes every npx spawn re-resolve the dist-tag against the
        // npm registry; combined with mcp-cli's timeout-less request wait this
        // hung whole runs (2026-07-11). The package spec must pin a version.
        let config = build_chrome_devtools_server_config(true, true, "/tmp/mcp.log", false);
        let args = config["args"].as_array().expect("args array");
        let pkg = args
            .iter()
            .filter_map(|a| a.as_str())
            .find(|a| a.starts_with("chrome-devtools-mcp"))
            .expect("chrome-devtools-mcp package argument");
        assert!(
            !pkg.ends_with("@latest"),
            "chrome-devtools-mcp must be version-pinned, got {pkg}"
        );
        let version = pkg.rsplit('@').next().unwrap_or_default();
        assert!(
            version.chars().next().is_some_and(|c| c.is_ascii_digit()),
            "expected an explicit pinned version, got {pkg}"
        );
    }

    #[test]
    fn classifies_transport_errors_for_reconnect() {
        // Transport failures earn a session reset + loud error (exact phrases
        // from mcp-cli's StdioClient surface inside CliError's `Details:`
        // line); the call is never replayed — see mcp_error_is_transport...
        for transport in [
            "MCP tool 'click' timed out after 90s",
            "Error [SERVER_CONNECTION_FAILED]: x\n  Details: Failed to send request to process stdin",
            "Error [TOOL_EXECUTION_FAILED]: x\n  Details: Server process exited unexpectedly. Last stderr:\nnpm error",
            "Error [SERVER_CONNECTION_FAILED]: x\n  Details: Stdio response receiver canceled",
            "Failed to start chrome-devtools MCP server: timed out after 120s",
        ] {
            assert!(
                mcp_error_is_transport(transport),
                "expected transport-class error: {transport}"
            );
        }
        // ...application-level tool errors must NOT reset the session — the
        // transport is fine and the caller needs the original error.
        for app_level in [
            "MCP tool call failed: Tool \"click\" execution failed: element not found",
            "MCP tool call failed: Tool \"evaluate_script\" execution failed: TypeError: x is undefined",
        ] {
            assert!(
                !mcp_error_is_transport(app_level),
                "expected app-level error to pass through: {app_level}"
            );
        }
    }

    #[test]
    fn filters_noisy_mcp_performance_issue_logs() {
        assert!(is_noisy_mcp_log(
            "No handler registered for issue code PerformanceIssue"
        ));
        assert!(is_noisy_mcp_log(
            "[chrome-devtools] No handler registered for issue code PerformanceIssue"
        ));
        assert!(!is_noisy_mcp_log(
            "Server process exited unexpectedly with error"
        ));
        assert!(!is_noisy_mcp_log("Error: connection refused"));
    }

    #[test]
    fn loads_chrome_devtools_config_from_valid_json() {
        let temp_dir = make_test_dir("mcp-config-test");
        std::fs::create_dir_all(&temp_dir).unwrap();
        let config_path = temp_dir.join("mcp_servers.json");
        std::fs::write(
            &config_path,
            r#"{
                "mcpServers": {
                    "chrome-devtools": {
                        "command": "npx",
                        "args": ["-y", "chrome-devtools-mcp@1.7.0"]
                    }
                }
            }"#,
        )
        .unwrap();

        let loaded = load_chrome_devtools_config(&config_path.to_string_lossy()).unwrap();
        assert_eq!(loaded.command, "npx");
        assert_eq!(
            loaded.args,
            Some(vec![
                "-y".to_string(),
                "chrome-devtools-mcp@1.7.0".to_string()
            ])
        );

        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn piped_stdin_grace_skips_silent_pipe_when_prompt_argument_present() {
        // Agent harnesses (Claude Code / Codex) run commands with a non-tty
        // stdin they may never close; blocking on EOF hung whole runs
        // (2026-07-11). With a prompt argument in hand, a silent pipe must be
        // treated as "no piped input" after the grace period.
        let (_probe_tx, probe_rx) = std::sync::mpsc::channel::<StdinProbe>();
        let (_data_tx, data_rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        let out = recv_piped_stdin(&probe_rx, &data_rx, Duration::from_millis(50), true)
            .expect("silent pipe should yield empty stdin, not an error");
        assert_eq!(out, "");
    }

    #[test]
    fn piped_stdin_reads_live_pipe_to_eof_when_prompt_argument_present() {
        // A pipe that delivers data keeps the documented combine behavior:
        // `cat notes.md | ask-bridge '摘要'` must still append stdin.
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (data_tx, data_rx) = std::sync::mpsc::channel();
        probe_tx.send(StdinProbe::Data).unwrap();
        data_tx.send(Ok("piped context".to_string())).unwrap();
        let out = recv_piped_stdin(&probe_rx, &data_rx, Duration::from_millis(50), true)
            .expect("live pipe should be read");
        assert_eq!(out, "piped context");
    }

    #[test]
    fn piped_stdin_waits_unbounded_when_no_prompt_argument() {
        // Without a prompt argument stdin IS the prompt: keep upstream's
        // unbounded wait even when data arrives long after any grace window.
        let (_probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (data_tx, data_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            let _ = data_tx.send(Ok("stdin is the prompt".to_string()));
        });
        let out = recv_piped_stdin(&probe_rx, &data_rx, Duration::from_millis(10), false)
            .expect("unbounded wait should return the piped prompt");
        assert_eq!(out, "stdin is the prompt");
    }

    #[test]
    fn builds_direct_quiet_mcp_configs() {
        fn config_args(config: &serde_json::Value) -> Vec<&str> {
            config["args"]
                .as_array()
                .expect("MCP config should contain an args array")
                .iter()
                .map(|arg| arg.as_str().expect("MCP arguments should be strings"))
                .collect()
        }

        let log_path = r"C:\Temp\ask bridge\chrome-devtools-mcp.log";
        let quiet_windows = build_chrome_devtools_server_config(true, true, log_path, true);
        let verbose_windows = build_chrome_devtools_server_config(false, true, log_path, true);
        let quiet_unix = build_chrome_devtools_server_config(true, true, log_path, false);
        let quiet_args = config_args(&quiet_windows);
        let verbose_args = config_args(&verbose_windows);

        assert_eq!(quiet_windows["command"].as_str(), Some("npx.cmd"));
        assert_eq!(verbose_windows["command"].as_str(), Some("npx.cmd"));
        assert_eq!(quiet_unix["command"].as_str(), Some("npx"));
        for required in [
            MCP_PACKAGE_SPEC,
            "--browser-url=http://127.0.0.1:9223",
            "--headless",
            "--logFile",
            log_path,
        ] {
            assert!(quiet_args.contains(&required));
            assert!(verbose_args.contains(&required));
        }
        assert!(quiet_args.contains(&"--no-usage-statistics"));
        assert!(quiet_args.contains(&"--no-performance-crux"));
        assert!(!verbose_args.contains(&"--no-usage-statistics"));
        assert!(!verbose_args.contains(&"--no-performance-crux"));
        assert!(!quiet_args.iter().any(|arg| arg.contains("2>nul")));
        assert_eq!(quiet_windows["env"]["CI"].as_str(), Some("1"));
        assert!(verbose_windows.get("env").is_none());
    }

    #[test]
    fn parses_script_result_containing_markdown_code_fence() {
        let markdown = "說明\n```rust\nfn main() { println!(\"ok\"); }\n```\n結尾";
        let encoded = serde_json::to_string(markdown).expect("markdown should serialize");
        let result = serde_json::json!({
            "content": [{
                "type": "text",
                "text": format!("Script ran on page and returned:\n```json\n{}\n```", encoded)
            }]
        });

        assert_eq!(
            parse_script_result(&result).expect("script result should parse"),
            serde_json::Value::String(markdown.to_string())
        );
    }

    #[test]
    fn rejects_malformed_script_fence_without_leaking_payload() {
        let secret = "private-response-content";
        let encoded = serde_json::to_string(secret).expect("secret should serialize");

        for text in [
            format!("Script ran on page and returned:\n```json\n{}", encoded),
            format!(
                "Script ran on page and returned:\n```json\n{} trailing-data\n```",
                encoded
            ),
        ] {
            let result = serde_json::json!({
                "content": [{ "type": "text", "text": text }]
            });
            let error = parse_script_result(&result).expect_err("malformed fence should fail");

            assert!(!error.contains(secret));
        }
    }

    #[test]
    fn rejects_malformed_script_shape_without_leaking_payload() {
        let secret = "private-response-content";
        let result = serde_json::json!({
            "content": [{ "type": "text", "unexpected": secret }]
        });
        let error = parse_script_result(&result).expect_err("malformed shape should fail");

        assert!(!error.contains(secret));
        assert!(error.contains("Could not extract text field"));
    }

    #[test]
    fn retries_image_scan_after_empty_result_when_dom_is_not_ready() {
        let attempts = std::cell::Cell::new(0usize);
        let image = serde_json::json!({
            "dataUrl": "data:image/png;base64,iVBORw0KGgo="
        });

        let images = wait_for_images(Duration::from_secs(1), Duration::ZERO, |_| {
            let attempt = attempts.get();
            attempts.set(attempt + 1);

            Ok(ImageScanResult {
                images: if attempt == 0 {
                    Vec::new()
                } else {
                    vec![image.clone()]
                },
                should_retry: true,
            })
        })
        .expect("a later DOM scan should return the generated image");

        assert_eq!(images, vec![image]);
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn does_not_retry_when_image_scan_reports_no_image_expected() {
        let attempts = std::cell::Cell::new(0usize);
        let images = wait_for_images(Duration::from_secs(1), Duration::ZERO, |_| {
            attempts.set(attempts.get() + 1);
            Ok(ImageScanResult {
                images: Vec::new(),
                should_retry: false,
            })
        })
        .expect("a text-only response should finish without an image");

        assert!(images.is_empty());
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn scans_text_only_response_after_image_wait_budget_is_exhausted() {
        let mut attempts = 0;
        let images = wait_for_images(Duration::ZERO, Duration::from_secs(1), |remaining| {
            assert_eq!(remaining, Duration::ZERO);
            attempts += 1;
            Ok(ImageScanResult {
                images: Vec::new(),
                should_retry: false,
            })
        })
        .expect("an exhausted image budget must not fail a completed text-only response");

        assert!(images.is_empty());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn times_out_when_image_scan_stays_not_ready() {
        let mut attempts = 0;
        let error = wait_for_images(Duration::ZERO, Duration::ZERO, |_| {
            attempts += 1;
            Ok(ImageScanResult {
                images: Vec::new(),
                should_retry: true,
            })
        })
        .expect_err("a permanently pending image should time out");

        assert!(error.contains("generated images"));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn fails_incomplete_chatgpt_image_response_after_progress_disappears() {
        let mut state = ChatGptImageResponseState::default();
        state.observe(&serde_json::json!({
            "isNew": true,
            "imageProgressMarkerPresent": true,
            "imageProgress": 100,
            "imageCandidateCount": 0,
        }));
        state.observe(&serde_json::json!({
            "isNew": true,
            "imageProgressMarkerPresent": false,
            "imageCandidateCount": 0,
        }));

        assert!(state.ensure_completed(false).is_err());
        assert!(state.ensure_completed(true).is_ok());
    }

    #[test]
    fn fails_incomplete_chatgpt_image_response_without_a_percentage() {
        let mut state = ChatGptImageResponseState::default();
        state.observe(&serde_json::json!({
            "isNew": true,
            "imageProgressMarkerPresent": false,
            "imageCandidateCount": 1,
        }));

        assert!(state.ensure_completed(false).is_err());
    }

    #[test]
    fn preserves_text_only_and_old_response_timeout_behavior() {
        let mut state = ChatGptImageResponseState::default();
        assert!(state.ensure_completed(false).is_ok());
        state.observe(&serde_json::json!({
            "isNew": false,
            "imageProgressMarkerPresent": true,
            "imageCandidateCount": 1,
        }));
        state.observe(&serde_json::json!({
            "isNew": true,
            "imageProgressMarkerPresent": false,
            "imageCandidateCount": 0,
        }));

        assert!(state.ensure_completed(false).is_ok());
        assert!(state.ensure_completed(true).is_ok());
    }

    #[test]
    fn handles_large_image_wait_timeout_without_overflow() {
        let images = wait_for_images(Duration::from_secs(u64::MAX), Duration::ZERO, |_| {
            Ok(ImageScanResult {
                images: Vec::new(),
                should_retry: false,
            })
        })
        .expect("a large timeout should not overflow Instant");

        assert!(images.is_empty());
    }

    fn make_test_dir(name: &str) -> std::path::PathBuf {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "ask_bridge_{}_{}_{}",
            name,
            std::process::id(),
            timestamp
        ))
    }

    #[test]
    fn parses_provider_as_global_argument() {
        let cli = Cli::try_parse_from(["ask-bridge", "--provider", "gemini", "login"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Gemini));
        assert!(matches!(cli.command, Some(Commands::Login)));

        let cli = Cli::try_parse_from(["ask-bridge", "login", "--provider", "gemini"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Gemini));
        assert!(matches!(cli.command, Some(Commands::Login)));
    }

    #[test]
    fn parses_config_command() {
        let cli = Cli::try_parse_from(["ask-bridge", "config", "--provider", "gemini"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Gemini));
        assert!(matches!(cli.command, Some(Commands::Config)));
    }

    #[test]
    fn parses_config_command_without_provider() {
        let cli = Cli::try_parse_from(["ask-bridge", "config"]).unwrap();
        assert_eq!(cli.provider, None);
        assert!(matches!(cli.command, Some(Commands::Config)));
    }

    #[test]
    fn parses_update_command() {
        let cli = Cli::try_parse_from(["ask-bridge", "update"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Update)));
    }

    #[test]
    fn leaves_provider_unset_when_cli_argument_is_missing() {
        let cli = Cli::try_parse_from(["ask-bridge", "hello"]).unwrap();
        assert_eq!(cli.provider, None);
    }

    #[test]
    fn parses_provider_from_config_json() {
        assert_eq!(
            parse_configured_provider(r#"{"provider":"gemini"}"#).unwrap(),
            Some(Provider::Gemini)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"chatgpt"}"#).unwrap(),
            Some(Provider::ChatGpt)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"chat-gpt"}"#).unwrap(),
            Some(Provider::ChatGpt)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"claude"}"#).unwrap(),
            Some(Provider::Claude)
        );
        assert_eq!(
            parse_configured_provider(r#"{"provider":"claude-ai"}"#).unwrap(),
            Some(Provider::Claude)
        );
        assert_eq!(parse_configured_provider(r#"{}"#).unwrap(), None);
    }

    #[test]
    fn resolves_provider_precedence() {
        assert_eq!(
            effective_provider(Some(Provider::ChatGpt), Some(Provider::Gemini)),
            Provider::ChatGpt
        );
        assert_eq!(
            effective_provider(None, Some(Provider::Gemini)),
            Provider::Gemini
        );
        assert_eq!(effective_provider(None, None), Provider::ChatGpt);
    }

    #[test]
    fn cli_provider_bypasses_invalid_config() {
        let provider = resolve_provider_with(Some(Provider::ChatGpt), || {
            Err("config should not be loaded".to_string())
        })
        .unwrap();

        assert_eq!(provider, Provider::ChatGpt);
    }

    #[test]
    fn resolves_provider_from_config_when_cli_provider_is_missing() {
        let provider = resolve_provider_with(None, || Ok(Some(Provider::Gemini))).unwrap();
        assert_eq!(provider, Provider::Gemini);
    }

    #[test]
    fn rejects_invalid_provider_in_config_json() {
        let err = parse_configured_provider(r#"{"provider":"copilot"}"#).unwrap_err();
        assert!(err.contains("Invalid provider"));
    }

    #[test]
    fn parses_browser_settings_from_config_json() {
        let settings = parse_browser_settings(
            r#"{"browserPath":"/Applications/ego lite.app/Contents/MacOS/ego lite","browserProfileDir":"/tmp/ego-profile"}"#,
        )
        .unwrap();
        assert_eq!(
            settings.browser_path.as_deref(),
            Some("/Applications/ego lite.app/Contents/MacOS/ego lite")
        );
        assert_eq!(settings.profile_dir.as_deref(), Some("/tmp/ego-profile"));

        // snake_case keys are accepted too, and blank values mean "unset".
        let settings =
            parse_browser_settings(r#"{"browser_path":"  ","browser_profile_dir":""}"#).unwrap();
        assert_eq!(settings, BrowserSettings::default());

        assert_eq!(
            parse_browser_settings(r#"{"provider":"gemini"}"#).unwrap(),
            BrowserSettings::default()
        );
        assert!(parse_browser_settings("not json").is_err());
    }

    #[test]
    fn browser_settings_precedence_is_cli_then_env_then_config() {
        let configured = BrowserSettings {
            browser_path: Some("/config/chrome".to_string()),
            profile_dir: Some("/config/profile".to_string()),
        };

        let resolved = browser_settings_with_env(
            None,
            None,
            Some("/env/brave".to_string()),
            None,
            configured.clone(),
        );
        assert_eq!(resolved.browser_path.as_deref(), Some("/env/brave"));
        assert_eq!(resolved.profile_dir.as_deref(), Some("/config/profile"));

        let resolved = browser_settings_with_env(
            Some("/cli/edge"),
            Some("/cli/profile"),
            Some("/env/brave".to_string()),
            Some("/env/profile".to_string()),
            configured.clone(),
        );
        assert_eq!(resolved.browser_path.as_deref(), Some("/cli/edge"));
        assert_eq!(resolved.profile_dir.as_deref(), Some("/cli/profile"));

        let resolved = browser_settings_with_env(None, None, None, None, configured);
        assert_eq!(resolved.browser_path.as_deref(), Some("/config/chrome"));
    }

    #[test]
    fn parses_browser_path_as_global_argument() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "config",
            "--browser-path",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ])
        .unwrap();
        assert!(matches!(cli.command, Some(Commands::Config)));
        assert_eq!(
            cli.browser_path.as_deref(),
            Some("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser")
        );

        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--browser-path",
            "/usr/bin/chromium",
            "--browser-profile-dir",
            "/tmp/chromium-profile",
            "hello",
        ])
        .unwrap();
        assert_eq!(cli.browser_path.as_deref(), Some("/usr/bin/chromium"));
        assert_eq!(
            cli.browser_profile_dir.as_deref(),
            Some("/tmp/chromium-profile")
        );
    }

    #[test]
    fn parses_temporary_flag_and_conflicts_with_session() {
        let cli = Cli::try_parse_from(["ask-bridge", "--temporary", "hello"]).unwrap();
        assert!(cli.temporary);

        // --temporary already implies --new, so combining them is allowed.
        let cli = Cli::try_parse_from(["ask-bridge", "--temporary", "--new", "hello"]).unwrap();
        assert!(cli.temporary && cli.new);

        // Resuming an existing (recorded) conversation contradicts a
        // temporary chat, in every session argument form.
        assert!(
            Cli::try_parse_from(["ask-bridge", "--temporary", "--session", "abc", "hello"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["ask-bridge", "--temporary", "--session-id", "abc", "hello"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "ask-bridge",
                "--temporary",
                "--session-url",
                "https://chatgpt.com/c/abc",
                "hello"
            ])
            .is_err()
        );
    }

    #[test]
    fn temporary_chat_urls_and_mode_names() {
        assert_eq!(
            Provider::ChatGpt.temporary_start_url(),
            "https://chatgpt.com/?temporary-chat=true"
        );
        assert_eq!(
            Provider::Gemini.temporary_start_url(),
            "https://gemini.google.com/app"
        );
        assert_eq!(
            Provider::Claude.temporary_start_url(),
            "https://claude.ai/new"
        );
        assert_eq!(Provider::ChatGpt.temporary_mode_name(), "Temporary chat");
        assert_eq!(Provider::Gemini.temporary_mode_name(), "Temporary chat");
        assert_eq!(Provider::Claude.temporary_mode_name(), "Incognito chat");
    }

    #[test]
    fn temporary_chat_script_embeds_helper_and_provider() {
        let script = temporary_chat_script(Provider::Claude, "inspectTemporaryChat");
        assert!(script.contains("AskBridgeTemporaryChat"));
        assert!(script.contains("inspectTemporaryChat(\"claude\", document)"));
    }

    #[test]
    fn configured_browser_path_must_exist() {
        let existing = std::env::current_exe().unwrap();
        let existing = existing.to_string_lossy().to_string();
        assert_eq!(
            validate_configured_browser_path(&existing).unwrap(),
            existing
        );
        assert_eq!(
            resolve_browser_path(&BrowserSettings {
                browser_path: Some(existing.clone()),
                profile_dir: None,
            })
            .unwrap(),
            existing
        );

        let err = validate_configured_browser_path("/definitely/not/a/browser-ask-bridge-test")
            .unwrap_err();
        assert!(err.contains("does not exist"));
        assert!(err.contains("/definitely/not/a/browser-ask-bridge-test"));
    }

    #[test]
    fn derives_per_browser_profile_stem() {
        assert_eq!(
            browser_profile_stem("/Applications/ego lite.app/Contents/MacOS/ego lite"),
            "ego-lite"
        );
        assert_eq!(
            browser_profile_stem(r"C:\Program Files\BraveSoftware\Brave-Browser\brave.exe"),
            "brave"
        );
        assert_eq!(
            browser_profile_stem("/usr/bin/google-chrome-stable"),
            "google-chrome-stable"
        );
        assert_eq!(browser_profile_stem(""), "browser");
    }

    #[test]
    fn effective_profile_prefers_explicit_dir_then_per_browser_dir() {
        let base = make_test_dir("browser_profile");
        let explicit = base.join("explicit");
        let settings = BrowserSettings {
            browser_path: Some("/any/browser".to_string()),
            profile_dir: Some(explicit.to_string_lossy().to_string()),
        };
        let resolved = effective_chrome_profile_path(&settings).unwrap();
        assert_eq!(resolved, explicit.to_string_lossy().to_string());
        assert!(explicit.is_dir());

        // A custom browser without an explicit dir gets a per-browser profile
        // under the real config home; only the name shape is asserted here.
        let settings = BrowserSettings {
            browser_path: Some("/Applications/ego lite.app/Contents/MacOS/ego lite".to_string()),
            profile_dir: None,
        };
        let resolved = effective_chrome_profile_path(&settings).unwrap();
        assert!(
            resolved.ends_with(".config/ask-bridge/ego-lite-profile")
                || resolved.ends_with(r"ask-bridge\ego-lite-profile"),
            "unexpected per-browser profile: {}",
            resolved
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn merging_config_fields_preserves_other_keys() {
        let mut object: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"provider":"gemini","browserPath":"/x/brave"}"#).unwrap();
        merge_config_fields(
            &mut object,
            &[("browserProfileDir", Some(serde_json::json!("/p")))],
        );
        assert_eq!(object["provider"], serde_json::json!("gemini"));
        assert_eq!(object["browserPath"], serde_json::json!("/x/brave"));
        assert_eq!(object["browserProfileDir"], serde_json::json!("/p"));

        merge_config_fields(&mut object, &[("browserPath", None)]);
        assert!(!object.contains_key("browserPath"));
        assert_eq!(object["provider"], serde_json::json!("gemini"));
    }

    #[test]
    fn parses_close_command() {
        let cli = Cli::try_parse_from(["ask-bridge", "close"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Close)));
    }

    #[test]
    fn hides_debug_commands_from_help() {
        let mut command = Cli::command();
        let help = command.render_long_help().to_string();

        assert!(!help.contains("\n  open"));
        assert!(!help.contains("\n  get"));
        assert!(!help.contains("\n  dump"));
        assert!(!help.contains("\n  screenshot"));
        assert!(help.contains("\n  login"));
        assert!(help.contains("\n  close"));
        assert!(help.contains("\n  update"));
    }

    #[test]
    fn still_parses_hidden_debug_commands() {
        let cli = Cli::try_parse_from(["ask-bridge", "open"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Open { .. })));

        let cli = Cli::try_parse_from(["ask-bridge", "get"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Get { .. })));

        let cli = Cli::try_parse_from(["ask-bridge", "dump"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Dump)));

        let cli = Cli::try_parse_from(["ask-bridge", "screenshot"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Screenshot)));
    }

    #[test]
    fn parses_verbose_get_command_flag() {
        let url = "https://chatgpt.com/c/6a50fe34-43c0-83ee-ab86-d41adf91625e";
        let cli = Cli::try_parse_from(["ask-bridge", "get", "--verbose", url]).unwrap();
        if let Some(Commands::Get {
            url: parsed_url,
            verbose,
        }) = cli.command
        {
            assert_eq!(parsed_url, Some(url.to_string()));
            assert!(verbose);
        } else {
            panic!("expected get command");
        }
        assert!(!cli.verbose);
    }

    #[test]
    fn rejects_unknown_provider() {
        assert!(Cli::try_parse_from(["ask-bridge", "--provider", "copilot", "hello"]).is_err());
    }

    #[test]
    fn parses_claude_provider_argument() {
        let cli = Cli::try_parse_from(["ask-bridge", "--provider", "claude", "hello"]).unwrap();
        assert_eq!(cli.provider, Some(Provider::Claude));
    }

    #[test]
    fn parses_session_id_alias_and_rejects_new_session_conflict() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "chatgpt",
            "--session-id",
            "conversation-123",
            "continue",
        ])
        .unwrap();
        assert_eq!(cli.session.as_deref(), Some("conversation-123"));

        assert!(
            Cli::try_parse_from([
                "ask-bridge",
                "--new",
                "--session",
                "conversation-123",
                "continue",
            ])
            .is_err()
        );
    }

    #[test]
    fn maps_provider_urls() {
        assert_eq!(
            Provider::from_url("https://chatgpt.com/c/abc"),
            Some(Provider::ChatGpt)
        );
        assert_eq!(
            Provider::from_url("https://gemini.google.com/app/abc"),
            Some(Provider::Gemini)
        );
        assert_eq!(
            Provider::from_url("https://claude.ai/chat/abc"),
            Some(Provider::Claude)
        );
        assert_eq!(Provider::from_url("https://example.com"), None);
        assert_eq!(
            Provider::from_url("https://example.com/?next=https://chatgpt.com/c/abc"),
            None
        );
        assert_eq!(Provider::from_url("http://chatgpt.com/c/abc"), None);
    }

    #[test]
    fn resolves_session_ids_for_each_provider() {
        assert_eq!(
            resolve_session_target(Provider::ChatGpt, true, "chat-123").unwrap(),
            (
                Provider::ChatGpt,
                "https://chatgpt.com/c/chat-123".to_string()
            )
        );
        assert_eq!(
            resolve_session_target(Provider::Gemini, true, "gemini_123").unwrap(),
            (
                Provider::Gemini,
                "https://gemini.google.com/app/gemini_123".to_string()
            )
        );
        assert_eq!(
            resolve_session_target(Provider::Claude, true, "claude-123").unwrap(),
            (
                Provider::Claude,
                "https://claude.ai/chat/claude-123".to_string()
            )
        );
    }

    #[test]
    fn session_url_infers_provider_unless_cli_provider_conflicts() {
        let target =
            resolve_session_target(Provider::Gemini, false, "https://chatgpt.com/c/chat-123")
                .unwrap();
        assert_eq!(target.0, Provider::ChatGpt);
        assert_eq!(target.1, "https://chatgpt.com/c/chat-123");

        let error =
            resolve_session_target(Provider::Gemini, true, "https://chatgpt.com/c/chat-123")
                .unwrap_err();
        assert!(error.contains("but --provider selected Gemini"));
    }

    #[test]
    fn rejects_invalid_session_urls_and_ids() {
        for invalid in [
            "https://example.com/c/chat-123",
            "https://chatgpt.com/",
            "https://gemini.google.com/app",
            "https://claude.ai/chat/",
            "../chat-123",
            "chat/123",
        ] {
            assert!(
                resolve_session_target(Provider::ChatGpt, false, invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn parses_chatgpt_agent_prompt_with_chinese_agent_name() {
        assert_eq!(
            parse_chatgpt_agent_prompt(
                "@智慧 研究多奇數位創意有限公司的發展沿革與創辦人的豐功偉業"
            ),
            Some(ChatGptAgentPrompt {
                agent_mention: "@智慧",
                body: "研究多奇數位創意有限公司的發展沿革與創辦人的豐功偉業"
            })
        );
    }

    #[test]
    fn parses_chatgpt_agent_prompt_with_ten_character_agent_name() {
        assert_eq!(
            parse_chatgpt_agent_prompt("@一二三四五六七八九十 查資料"),
            Some(ChatGptAgentPrompt {
                agent_mention: "@一二三四五六七八九十",
                body: "查資料"
            })
        );
    }

    #[test]
    fn trims_extra_whitespace_between_chatgpt_agent_and_body() {
        assert_eq!(
            parse_chatgpt_agent_prompt("@智慧 \n\t查資料").unwrap().body,
            "查資料"
        );
    }

    #[test]
    fn rejects_invalid_chatgpt_agent_prompt_shapes() {
        assert_eq!(parse_chatgpt_agent_prompt("智慧 查資料"), None);
        assert_eq!(parse_chatgpt_agent_prompt("@ 查資料"), None);
        assert_eq!(parse_chatgpt_agent_prompt("@智慧"), None);
        assert_eq!(parse_chatgpt_agent_prompt("@智慧   "), None);
        assert_eq!(
            parse_chatgpt_agent_prompt("@一二三四五六七八九十甲 查資料"),
            None
        );
    }

    #[test]
    fn extracts_snapshot_uid_from_common_formats() {
        assert_eq!(
            extract_snapshot_uid(r#"- button "上傳檔案" [uid="1_23"]"#),
            Some("1_23".to_string())
        );
        assert_eq!(
            extract_snapshot_uid(r#"- button "Upload file" uid=42"#),
            Some("42".to_string())
        );
    }

    #[test]
    fn finds_snapshot_uid_with_include_and_exclude_terms() {
        let snapshot = r#"
            - button "加入雲端硬碟檔案" [uid="1_10"]
            - menuitem "上傳檔案. 文件、資料、程式碼檔案" [uid="1_11"]
        "#;
        assert_eq!(
            find_snapshot_uid(snapshot, &["上傳檔案"], &["雲端"]),
            Some("1_11".to_string())
        );
    }

    #[test]
    fn rejects_gemini_image_attachments() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "gemini",
            "--image",
            "token.png",
            "read",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Gemini, &cli).is_err());
    }

    #[test]
    fn allows_claude_image_and_file_attachments() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "claude",
            "--image",
            "token.png",
            "--file",
            "token.txt",
            "read",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Claude, &cli).is_ok());
    }

    #[test]
    fn allows_grok_image_attachments() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "grok",
            "--image",
            "first.png",
            "--image",
            "second.jpg",
            "describe",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Grok, &cli).is_ok());
    }

    #[test]
    fn keeps_grok_document_and_image_output_attachments_unsupported() {
        let file_cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "grok",
            "--file",
            "notes.pdf",
            "summarize",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Grok, &file_cli).is_err());

        let image_output_cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "grok",
            "--image-output",
            "generated.png",
            "draw",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Grok, &image_output_cli).is_err());

        let temporary_cli =
            Cli::try_parse_from(["ask-bridge", "--provider", "grok", "--temporary", "hello"])
                .unwrap();
        assert!(validate_provider_feature_support(Provider::Grok, &temporary_cli).is_err());
    }

    #[test]
    fn grok_attachment_confirmation_requires_exact_names_and_counts() {
        let expected = vec!["photo.png".to_string(), "photo-copy.png".to_string()];
        let partial = vec!["photo-copy.png".to_string()];
        let complete = vec!["photo.png".to_string(), "photo-copy.png".to_string()];

        assert!(!attachment_names_cover_expected(&expected, &partial));
        assert!(attachment_names_cover_expected(&expected, &complete));
        assert!(!attachment_names_cover_expected(
            &["a.png".to_string()],
            &["Fast".to_string()]
        ));
        assert!(!attachment_names_cover_expected(
            &["photo.png".to_string(), "photo.png".to_string()],
            &["photo.png".to_string()]
        ));
    }

    #[test]
    fn grok_attachment_confirmation_uses_visible_composer_preview_list() {
        let script = composer_attachment_names_js();

        assert!(script.contains("findVisibleComposer(composerSelectors)"));
        assert!(script.contains("composer.closest('.query-bar')"));
        assert!(script.contains("[role=\"list\"] > [role=\"listitem\"]"));
        assert!(!script.contains("document.body"));
        assert!(!script.contains("includes("));
    }

    #[test]
    fn allows_gemini_file_attachments() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "gemini",
            "--file",
            "token.txt",
            "read",
        ])
        .unwrap();
        assert!(validate_provider_feature_support(Provider::Gemini, &cli).is_ok());
    }

    #[test]
    fn parses_reasoning_cli_argument() {
        let cli = Cli::try_parse_from([
            "ask-bridge",
            "--provider",
            "chatgpt",
            "--model",
            "GPT-5.6 Sol",
            "--reasoning",
            "high",
            "solve",
        ])
        .unwrap();

        assert_eq!(cli.model.as_deref(), Some("GPT-5.6 Sol"));
        assert_eq!(cli.reasoning.as_deref(), Some("high"));
    }

    #[test]
    fn resolves_chatgpt_model_and_reasoning_independently() {
        let plan =
            resolve_selection_plan(Provider::ChatGpt, Some("GPT-5.6 Sol"), Some("medium")).unwrap();

        assert_eq!(plan.model.as_deref(), Some("GPT-5.6 Sol"));
        assert_eq!(plan.reasoning, Some(ReasoningRequest::ChatGptMedium));
        assert!(!plan.used_legacy_model);
    }

    #[test]
    fn chatgpt_selectors_cover_redesigned_composer_and_turns() {
        let composers: Vec<String> =
            serde_json::from_str(Provider::ChatGpt.composer_selectors_json()).unwrap();
        assert_eq!(
            composers.first().map(String::as_str),
            Some(r#"[data-composer-markdown][contenteditable="true"]"#)
        );
        assert!(composers.contains(&"#prompt-textarea".to_string()));

        let send: Vec<String> =
            serde_json::from_str(Provider::ChatGpt.send_button_selectors_json()).unwrap();
        assert!(send.contains(&r#"form[data-chatgpt-composer] button[type="submit"]"#.to_string()));
        let stop: Vec<String> =
            serde_json::from_str(Provider::ChatGpt.stop_button_selectors_json()).unwrap();
        assert!(stop.contains(&r#"button[aria-label*="停止"]"#.to_string()));

        for selector in [
            Provider::ChatGpt.assistant_selector(),
            Provider::ChatGpt.latest_response_selector(),
        ] {
            assert!(selector.contains(r#"[data-message-author-role="assistant"]"#));
            assert!(selector.contains(r#"[data-content-search-unit-key$=":assistant"]"#));
            // Image-only replies have no assistant unit key, only the gallery.
            assert!(selector.contains(
                r#"[data-chatgpt-search-message-ids]:has([data-testid="generated-image-gallery"])"#
            ));
        }
        assert_eq!(
            Provider::ChatGpt.response_content_selector(),
            r#"[data-markdown-text-style="assistant-message"]"#
        );
    }

    #[test]
    fn chatgpt_ready_check_accepts_composer_or_login_page() {
        let script = Provider::ChatGpt.ready_check_js();
        assert!(script.contains(r#"[data-composer-markdown][contenteditable="true"]"#));
        assert!(script.contains("prompt-textarea"));
        assert!(script.contains(r#"[data-testid="login-form"]"#));
        assert!(script.contains(r"/\/(auth|login|signup)(\/|$)/i"));
        assert!(script.contains("hasAuthButton"));
        assert!(script.contains("免費註冊"));
    }

    #[test]
    fn chatgpt_login_signals_recognize_redesigned_composer_and_profile_menu() {
        let script = Provider::ChatGpt.login_signals_js();
        assert!(script.contains(r#"[data-composer-markdown][contenteditable="true"]"#));
        assert!(script.contains(r#"button[aria-label*="個人檔案"]"#));
    }

    #[test]
    fn chatgpt_chat_mode_script_targets_chat_composer() {
        let script = chatgpt_chat_mode_script();
        assert!(script.contains("form[data-chatgpt-composer]"));
        assert!(script.contains(":scope > button[aria-pressed]"));
        assert!(script.contains("chat|對話|对话"));
        assert!(script.contains("buttons[0]"));
    }

    fn code_block(lang: &str, code: &str) -> CodeBlockSource {
        CodeBlockSource {
            lang: lang.to_string(),
            code: code.to_string(),
        }
    }

    #[test]
    fn repairs_collapsed_chatgpt_code_blocks_from_editor_state() {
        let copied =
            "### 範例\n\n```\ncity = \"台北\"message = f\"歡迎\"print(message)\n```\n\n結尾";
        let repaired = repair_markdown_code_blocks(
            copied,
            &[code_block(
                "python",
                "city = \"台北\"\nmessage = f\"歡迎\"\nprint(message)",
            )],
        );
        assert_eq!(
            repaired,
            "### 範例\n\n```python\ncity = \"台北\"\nmessage = f\"歡迎\"\nprint(message)\n```\n\n結尾"
        );
    }

    #[test]
    fn repairs_multiple_code_blocks_in_order_and_keeps_existing_info() {
        let copied = "a\n```\nx\n```\nb\n```js\ny\n```\nc";
        let repaired = repair_markdown_code_blocks(
            copied,
            &[
                code_block("rust", "fn main() {}"),
                code_block("", "let y = 1;"),
            ],
        );
        assert_eq!(
            repaired,
            "a\n```rust\nfn main() {}\n```\nb\n```js\nlet y = 1;\n```\nc"
        );
    }

    #[test]
    fn repairs_indented_code_blocks_inside_lists() {
        let copied = "* step\n  ```\n  a b\n  ```";
        let repaired = repair_markdown_code_blocks(copied, &[code_block("sh", "a\nb")]);
        assert_eq!(repaired, "* step\n  ```sh\n  a\n  b\n  ```");
    }

    #[test]
    fn lengthens_repaired_fence_when_code_contains_backticks() {
        let copied = "```\nold\n```";
        let repaired =
            repair_markdown_code_blocks(copied, &[code_block("md", "```rust\nfn x() {}\n```")]);
        assert_eq!(repaired, "````md\n```rust\nfn x() {}\n```\n````");
    }

    #[test]
    fn keeps_markdown_when_code_blocks_cannot_be_paired() {
        let copied = "```\na\n```\n\n```\nb\n```";
        assert_eq!(
            repair_markdown_code_blocks(copied, &[code_block("rust", "x")]),
            copied
        );
        assert_eq!(repair_markdown_code_blocks("no code", &[]), "no code");

        let unterminated = "```\na";
        assert_eq!(
            repair_markdown_code_blocks(unterminated, &[code_block("rust", "x")]),
            unterminated
        );
    }

    #[test]
    fn read_code_block_helper_supports_codemirror_and_background_rendering() {
        assert!(READ_CODE_BLOCK_JS.contains("editor.cmTile && editor.cmTile.view"));
        assert!(READ_CODE_BLOCK_JS.contains(".cm-line"));
        assert!(READ_CODE_BLOCK_JS.contains(r#"[data-markdown-copy="exclude"]"#));
    }

    #[test]
    fn resolves_chatgpt_reasoning_aliases() {
        for (value, expected) in [
            ("auto", ReasoningRequest::ChatGptAuto),
            ("自動", ReasoningRequest::ChatGptAuto),
            ("智慧", ReasoningRequest::ChatGptAuto),
            ("instant", ReasoningRequest::ChatGptInstant),
            ("即時", ReasoningRequest::ChatGptInstant),
            ("medium", ReasoningRequest::ChatGptMedium),
            ("中", ReasoningRequest::ChatGptMedium),
            ("中等", ReasoningRequest::ChatGptMedium),
            ("high", ReasoningRequest::ChatGptHigh),
            ("高", ReasoningRequest::ChatGptHigh),
            ("xhigh", ReasoningRequest::ChatGptExtraHigh),
            ("Extra High", ReasoningRequest::ChatGptExtraHigh),
            ("極高", ReasoningRequest::ChatGptExtraHigh),
        ] {
            let plan = resolve_selection_plan(Provider::ChatGpt, None, Some(value)).unwrap();
            assert_eq!(plan.reasoning, Some(expected), "unexpected alias {value}");
        }
    }

    #[test]
    fn converts_legacy_reasoning_like_model_values() {
        let chatgpt = resolve_selection_plan(Provider::ChatGpt, Some("高"), None).unwrap();
        assert_eq!(chatgpt.model, None);
        assert_eq!(chatgpt.reasoning, Some(ReasoningRequest::ChatGptHigh));
        assert!(chatgpt.used_legacy_model);

        let gemini = resolve_selection_plan(Provider::Gemini, Some("延伸思考"), None).unwrap();
        assert_eq!(gemini.model, None);
        assert_eq!(gemini.reasoning, Some(ReasoningRequest::GeminiExtended));
        assert!(gemini.used_legacy_model);
    }

    #[test]
    fn validates_gemini_extended_thinking_combinations() {
        let plan =
            resolve_selection_plan(Provider::Gemini, Some("3.1 Pro"), Some("extended")).unwrap();
        assert_eq!(plan.model.as_deref(), Some("3.1 Pro"));
        assert_eq!(plan.reasoning, Some(ReasoningRequest::GeminiExtended));

        let error = resolve_selection_plan(Provider::Gemini, Some("3.6 Flash"), Some("extended"))
            .unwrap_err();
        assert!(error.contains("incompatible"));
    }

    #[test]
    fn rejects_unsupported_or_ambiguous_reasoning_values() {
        let unsupported =
            resolve_selection_plan(Provider::ChatGpt, None, Some("ultra")).unwrap_err();
        assert!(unsupported.contains("auto, instant, medium, high, xhigh"));

        let ambiguous =
            resolve_selection_plan(Provider::ChatGpt, Some("高"), Some("high")).unwrap_err();
        assert!(ambiguous.contains("cannot be combined"));
    }

    #[test]
    fn rejects_claude_reasoning_without_changing_model_selection() {
        let error =
            resolve_selection_plan(Provider::Claude, Some("Sonnet"), Some("high")).unwrap_err();
        assert!(error.contains("Claude"));
        assert!(error.contains("--reasoning"));

        let plan = resolve_selection_plan(Provider::Claude, Some("Sonnet"), None).unwrap();
        assert_eq!(plan.model.as_deref(), Some("Sonnet"));
        assert_eq!(plan.reasoning, None);
    }

    #[test]
    fn preserves_claude_model_selector_script() {
        let target = serde_json::to_string("Sonnet").unwrap();
        let script = claude_model_switch_script(&target);

        assert!(script.contains(r#"[data-testid="model-selector-dropdown"]"#));
        assert!(script.contains("model|claude|opus|sonnet|haiku|fable"));
        assert!(script.contains("startsWith(target)"));
        assert!(script.contains(r#"const target = norm("Sonnet");"#));
    }

    #[test]
    fn preserves_provider_baselines_without_reasoning() {
        for provider in [Provider::ChatGpt, Provider::Gemini, Provider::Claude] {
            let plan = resolve_selection_plan(provider, None, None).unwrap();
            assert_eq!(plan, SelectionPlan::default());
        }
    }

    #[test]
    fn finds_linux_google_chrome_command_from_path() {
        let root = make_test_dir("chrome_path");
        let first_dir = root.join("first");
        let second_dir = root.join("second");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();

        let stable_path = first_dir.join("google-chrome-stable");
        let chrome_path = second_dir.join("google-chrome");
        std::fs::write(&stable_path, "").unwrap();
        std::fs::write(&chrome_path, "").unwrap();

        let path_env = std::env::join_paths([first_dir.as_os_str(), second_dir.as_os_str()])
            .expect("test PATH should be joinable");

        let found = find_linux_chrome_path(Some(path_env.as_os_str()), &[]);

        assert_eq!(found, Some(chrome_path.to_string_lossy().to_string()));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn finds_linux_chrome_from_standard_candidates_when_path_misses() {
        let root = make_test_dir("chrome_candidate");
        std::fs::create_dir_all(&root).unwrap();
        let chrome_path = root.join("google-chrome");
        std::fs::write(&chrome_path, "").unwrap();

        let chrome_path_str = chrome_path.to_string_lossy().to_string();
        let candidates = [chrome_path_str.as_str()];

        let found = find_linux_chrome_path(None, &candidates);

        assert_eq!(found, Some(chrome_path_str));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn returns_none_when_linux_chrome_is_missing() {
        assert_eq!(find_linux_chrome_path(None, &[]), None);
    }

    #[cfg(any(target_os = "linux", test))]
    #[test]
    fn wsl_chrome_candidates_includes_standard_windows_paths() {
        let candidates = wsl_chrome_candidates("/mnt/c/Users/alice/AppData/Local");
        assert_eq!(
            candidates,
            vec![
                "/mnt/c/Program Files/Google/Chrome/Application/chrome.exe".to_string(),
                "/mnt/c/Program Files (x86)/Google/Chrome/Application/chrome.exe".to_string(),
                "/mnt/c/Users/alice/AppData/Local/Google/Chrome/Application/chrome.exe".to_string(),
            ]
        );
    }

    #[cfg(any(target_os = "linux", test))]
    #[test]
    fn wsl_chrome_candidates_omits_user_path_when_local_app_data_is_unknown() {
        let candidates = wsl_chrome_candidates("");
        assert_eq!(candidates.len(), 2);
        assert!(
            !candidates
                .iter()
                .any(|candidate| candidate.contains("/Users/"))
        );
    }

    #[test]
    fn matches_profile_argument_with_quotes_and_slashes() {
        let command = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --remote-debugging-port=9223 "--user-data-dir=C:\Users\Will\.config\ask-bridge\chrome-profile""#;
        let profile_path = r"C:/Users/Will/.config/ask-bridge/chrome-profile";

        assert!(command_uses_profile(command, profile_path));
    }

    #[test]
    fn matches_profile_argument_when_value_is_separated_by_space() {
        let command = r#"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=9223 --user-data-dir /Users/will/.config/ask-bridge/chrome-profile"#;
        let profile_path = "/Users/will/.config/ask-bridge/chrome-profile";

        assert!(command_uses_profile(command, profile_path));
    }

    #[test]
    fn rejects_different_profile_argument() {
        let command = r#"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=9223 --user-data-dir=/Users/will/.config/other/chrome-profile"#;
        let profile_path = "/Users/will/.config/ask-bridge/chrome-profile";

        assert!(!command_uses_profile(command, profile_path));
    }

    #[test]
    fn rejects_profile_and_marker_prefixes_with_extra_suffixes() {
        let profile_path = r"C:\Users\Will\.config\ask-bridge\chrome-profile";
        let profile_copy =
            r#"chrome.exe --user-data-dir=C:\Users\Will\.config\ask-bridge\chrome-profile-copy"#;
        let marker_copy = "chrome.exe --ask-bridge-instance-copy";

        assert!(!command_uses_profile(profile_copy, profile_path));
        assert!(!command_identifies_ask_chrome(marker_copy, profile_path));
    }

    #[test]
    fn composer_without_account_or_auth_controls_has_logged_in_state() {
        let signals = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::LoggedIn);
    }

    #[test]
    fn chatgpt_login_signals_wait_for_ambiguous_auth_shell() {
        let script = Provider::ChatGpt.login_signals_js();

        assert!(script.starts_with("async () =>"));
        assert!(script.contains("earliestDecision"));
        assert!(script.contains("stableSince"));
        assert!(script.contains("let stable = false"));
        assert!(script.contains("JSON.stringify(nextSignals)"));
        assert!(script.contains("await new Promise"));
        assert!(script.contains("Date.now() + 5000"));
        assert!(script.contains("return { ...signals, stable }"));
    }

    #[test]
    fn account_control_has_logged_in_state() {
        let signals = LoginSignals {
            account: true,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::LoggedIn);
    }

    #[test]
    fn grok_auth_control_overrides_generic_account_menu() {
        let signals = LoginSignals {
            account: true,
            auth_control: true,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::Grok), LoginState::LoggedOut);
    }

    #[test]
    fn grok_login_detection_scopes_auth_links_to_site_ui() {
        let script = Provider::Grok.login_signals_js();

        assert!(script.contains("isConversationContent"));
        assert!(script.contains(r#"[data-testid="assistant-message"]"#));
        assert!(script.contains("|| isConversationContent(el)"));
        assert!(script.contains("url.origin === window.location.origin"));
        assert!(script.contains(r#"url.pathname);"#));
        assert!(script.contains("login|sign-in|sign-up|signup|auth"));
    }

    #[test]
    fn grok_composer_detection_skips_hidden_candidates() {
        let login_script = Provider::Grok.login_signals_js();
        let lookup_script = visible_composer_lookup_js();

        assert!(
            login_script.contains(
                ".flatMap((selector) => Array.from(document.querySelectorAll(selector)))"
            )
        );
        assert!(login_script.contains(".find((el) => isVisible(el) && !el.disabled"));
        assert!(
            lookup_script.contains(
                ".flatMap((selector) => Array.from(document.querySelectorAll(selector)))"
            )
        );
        assert!(lookup_script.contains(".find((el) => isVisible(el) && !el.disabled"));
        assert!(
            Provider::Grok
                .composer_selectors_json()
                .contains("textarea[aria-label*=")
        );
        assert!(Provider::Grok.composer_selectors_json().contains("Grok"));
    }

    #[test]
    fn auth_control_or_auth_path_has_logged_out_state() {
        let visible_auth_control = LoginSignals {
            account: false,
            auth_control: true,
            auth_path: false,
            composer: true,
            stable: true,
        };
        let auth_path = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: true,
            composer: false,
            stable: false,
        };

        assert_eq!(
            visible_auth_control.state(Provider::ChatGpt),
            LoginState::LoggedOut
        );
        assert_eq!(auth_path.state(Provider::ChatGpt), LoginState::LoggedOut);
    }

    #[test]
    fn empty_login_signals_have_unknown_state() {
        let signals = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: false,
            stable: true,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::Unknown);
    }

    #[test]
    fn unstable_chatgpt_signals_never_block_or_confirm_login() {
        for signals in [
            LoginSignals {
                account: false,
                auth_control: true,
                auth_path: false,
                composer: true,
                stable: false,
            },
            LoginSignals {
                account: false,
                auth_control: false,
                auth_path: false,
                composer: true,
                stable: false,
            },
        ] {
            assert_eq!(signals.state(Provider::ChatGpt), LoginState::Unknown);
        }
    }

    #[test]
    fn auth_path_overrides_stale_account_control() {
        let signals = LoginSignals {
            account: true,
            auth_control: false,
            auth_path: true,
            composer: true,
            stable: false,
        };

        assert_eq!(signals.state(Provider::ChatGpt), LoginState::LoggedOut);
    }

    #[test]
    fn gemini_composer_without_account_remains_unknown() {
        let signals = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::Gemini), LoginState::Unknown);
    }

    #[test]
    fn gemini_hidden_account_marker_is_logged_in() {
        let signals = LoginSignals {
            account: true, // script can detect marker even if hidden
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::Gemini), LoginState::LoggedIn);
    }

    #[test]
    fn claude_composer_without_account_remains_unknown() {
        let signals = LoginSignals {
            account: false,
            auth_control: false,
            auth_path: false,
            composer: true,
            stable: true,
        };

        assert_eq!(signals.state(Provider::Claude), LoginState::Unknown);
    }

    #[test]
    fn prefers_logged_in_provider_page_over_selected_page() {
        let pages = [
            PageLoginState {
                id: 2,
                selected: true,
                login_state: LoginState::LoggedOut,
            },
            PageLoginState {
                id: 7,
                selected: false,
                login_state: LoginState::LoggedIn,
            },
        ];

        assert_eq!(preferred_provider_page_id(&pages), Some(7));
    }

    #[test]
    fn falls_back_to_selected_provider_page_when_none_are_logged_in() {
        let pages = [
            PageLoginState {
                id: 2,
                selected: false,
                login_state: LoginState::Unknown,
            },
            PageLoginState {
                id: 7,
                selected: true,
                login_state: LoginState::LoggedOut,
            },
        ];

        assert_eq!(preferred_provider_page_id(&pages), Some(7));
    }

    #[test]
    fn identifies_the_only_new_page_without_reusing_existing_provider_tabs() {
        let before = [
            Page {
                id: 1,
                url: "https://chatgpt.com/c/existing".to_string(),
                selected: true,
            },
            Page {
                id: 2,
                url: "https://example.com/".to_string(),
                selected: false,
            },
        ];
        let after = [
            Page {
                id: 1,
                url: "https://chatgpt.com/c/existing".to_string(),
                selected: false,
            },
            Page {
                id: 2,
                url: "https://example.com/".to_string(),
                selected: false,
            },
            Page {
                id: 7,
                url: "https://chatgpt.com/".to_string(),
                selected: true,
            },
        ];

        assert_eq!(unique_new_page_id(&before, &after), Ok(7));
    }

    #[test]
    fn refuses_to_guess_when_new_page_identity_is_ambiguous() {
        let before = [Page {
            id: 1,
            url: "https://chatgpt.com/c/existing".to_string(),
            selected: true,
        }];
        let after = [
            Page {
                id: 1,
                url: "https://chatgpt.com/c/existing".to_string(),
                selected: false,
            },
            Page {
                id: 7,
                url: "https://chatgpt.com/".to_string(),
                selected: true,
            },
            Page {
                id: 8,
                url: "https://example.com/popup".to_string(),
                selected: false,
            },
        ];

        let error = unique_new_page_id(&before, &after).unwrap_err();
        assert!(error.contains("Could not uniquely identify"));
        assert!(error.contains("[7, 8]"));
    }

    #[test]
    fn refuses_to_reuse_an_existing_page_when_no_new_page_appears() {
        let before = [Page {
            id: 1,
            url: "https://chatgpt.com/c/existing".to_string(),
            selected: true,
        }];
        let after = [Page {
            id: 1,
            url: "https://chatgpt.com/c/existing".to_string(),
            selected: true,
        }];

        let error = unique_new_page_id(&before, &after).unwrap_err();
        assert!(error.contains("Could not identify the newly opened tab"));
    }

    #[test]
    fn parses_pages_with_bare_urls() {
        let pages =
            parse_pages("## Pages\n0: about:blank\n1: https://chatgpt.com/c/abc123 [selected]");

        assert_eq!(
            pages,
            vec![
                Page {
                    id: 0,
                    url: "about:blank".to_string(),
                    selected: false,
                },
                Page {
                    id: 1,
                    url: "https://chatgpt.com/c/abc123".to_string(),
                    selected: true,
                },
            ]
        );
    }

    #[test]
    fn parses_pages_with_titles_and_isolated_context() {
        let pages = parse_pages(concat!(
            "## Pages\n",
            "1: Ping pong reply (https://chatgpt.com/c/abc123) [selected]\n",
            "2: ChatGPT (https://chatgpt.com/c/def456)\n",
            "3: Weird (title) with parens (https://example.com/path_(disambiguation)) isolatedContext=incognito\n",
            "4: https://gemini.google.com/app [selected] isolatedContext=work",
        ));

        assert_eq!(
            pages,
            vec![
                Page {
                    id: 1,
                    url: "https://chatgpt.com/c/abc123".to_string(),
                    selected: true,
                },
                Page {
                    id: 2,
                    url: "https://chatgpt.com/c/def456".to_string(),
                    selected: false,
                },
                Page {
                    id: 3,
                    url: "https://example.com/path_(disambiguation)".to_string(),
                    selected: false,
                },
                Page {
                    id: 4,
                    url: "https://gemini.google.com/app".to_string(),
                    selected: true,
                },
            ]
        );
        assert!(Provider::ChatGpt.owns_url(&pages[0].url));
    }

    #[test]
    fn parses_extract_page_url_edge_cases() {
        assert_eq!(
            extract_page_url("ChatGPT (https://chatgpt.com/)"),
            "https://chatgpt.com/"
        );
        assert_eq!(
            extract_page_url("Page with (notes) in title (https://example.com/test)"),
            "https://example.com/test"
        );
        assert_eq!(
            extract_page_url("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(extract_page_url("about:blank"), "about:blank");
        assert_eq!(extract_page_url("New Tab (about:blank)"), "about:blank");
    }

    #[test]
    fn validates_websocket_handshake_completion() {
        let incomplete = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n";
        assert!(!websocket_handshake_is_complete(incomplete));

        let complete = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";
        assert!(websocket_handshake_is_complete(complete));
    }

    #[test]
    fn marker_identifies_ask_bridge_chrome_without_profile_argument() {
        let command = r#"chrome.exe --type=browser --ask-bridge-instance"#;

        assert!(command_identifies_ask_chrome(
            command,
            r"C:\Users\Will\.config\ask-bridge\chrome-profile"
        ));
    }

    #[test]
    fn parses_legacy_and_json_chrome_process_records() {
        assert_eq!(
            parse_chrome_process_record("15864\r\n"),
            Some(ChromeProcessRecord {
                pid: 15864,
                browser_id: None,
            })
        );
        assert_eq!(
            parse_chrome_process_record(r#"{"pid":20728,"browser_id":"browser-123"}"#),
            Some(ChromeProcessRecord {
                pid: 20728,
                browser_id: Some("browser-123".to_string()),
            })
        );
    }

    #[test]
    fn extracts_browser_id_from_cdp_version_response() {
        let body = r#"{"Browser":"Chrome/149","webSocketDebuggerUrl":"ws://127.0.0.1:9223/devtools/browser/browser-123"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length:{}\r\nContent-Type:application/json\r\n\r\n{}",
            body.len(),
            body
        );

        assert_eq!(
            browser_id_from_version_response(&response),
            Some("browser-123".to_string())
        );
        assert!(http_response_is_complete(response.as_bytes()));
        assert!(!http_response_is_complete(
            &response.as_bytes()[..response.len() - 1]
        ));

        let non_success = response.replacen("200 OK", "404 Not Found", 1);
        assert_eq!(browser_id_from_version_response(&non_success), None);
        assert_eq!(browser_id_from_version_response(body), None);

        let foreign_body = body.replace("127.0.0.1:9223", "example.com:9223");
        let foreign_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length:{}\r\n\r\n{}",
            foreign_body.len(),
            foreign_body
        );
        assert_eq!(browser_id_from_version_response(&foreign_response), None);

        let overflowing_length = format!(
            "HTTP/1.1 200 OK\r\nContent-Length:{}\r\n\r\n{{}}",
            usize::MAX
        );
        assert!(!http_response_is_complete(overflowing_length.as_bytes()));
    }

    #[test]
    fn build_chrome_process_record_prefers_unique_listener_pid() {
        let listeners = vec!["20728".to_string()];
        assert_eq!(
            build_chrome_process_record(&listeners, Some("browser-123")),
            Some(ChromeProcessRecord {
                pid: 20728,
                browser_id: Some("browser-123".to_string()),
            })
        );
    }

    #[test]
    fn build_chrome_process_record_requires_unambiguous_identity() {
        assert_eq!(
            build_chrome_process_record(
                &["20728".to_string(), "30000".to_string()],
                Some("browser-123")
            ),
            None
        );
        assert_eq!(
            build_chrome_process_record(&["20728".to_string()], None),
            None
        );
    }

    #[test]
    fn chrome_record_matches_current_checks_browser_identity_and_scope() {
        let record = ChromeProcessRecord {
            pid: 20728,
            browser_id: Some("browser-123".to_string()),
        };
        let single = vec!["20728".to_string()];
        let multiple = vec!["20728".to_string(), "30000".to_string()];

        assert!(chrome_record_matches_current(
            Some(&record),
            Some("browser-123"),
            &single
        ));
        assert!(!chrome_record_matches_current(
            Some(&record),
            Some("browser-456"),
            &single
        ));
        assert!(!chrome_record_matches_current(
            Some(&record),
            Some("browser-123"),
            &multiple
        ));
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn windows_netstat_parser_matches_exact_listening_port() {
        let output = concat!(
            "  TCP    127.0.0.1:9223    0.0.0.0:0    LISTENING    20728\r\n",
            "  TCP    127.0.0.1:92230   0.0.0.0:0    LISTENING    30000\r\n",
            "  TCP    [::1]:9223        [::]:0       LISTENING    20728\r\n",
            "  TCP    127.0.0.1:9223    127.0.0.1:50000 ESTABLISHED 40000\r\n",
            "  UDP    127.0.0.1:9223    *:*                       50000\r\n"
        );

        assert_eq!(
            parse_windows_netstat_listener_pids(output, 9223),
            vec!["20728".to_string()]
        );
    }

    #[test]
    fn finds_ask_owner_pids_and_deduplicates_results() {
        let listeners = vec![
            "30000".to_string(),
            "20728".to_string(),
            "20728".to_string(),
        ];
        let commands = std::collections::HashMap::from([
            ("20728", "chrome.exe --type=utility"),
            ("30000", "chrome.exe --type=gpu-process"),
            (
                "18000",
                "chrome.exe --remote-debugging-port=9223 --ask-bridge-instance",
            ),
            (
                "15000",
                "chrome.exe --user-data-dir=C:\\Users\\Chris\\.config\\ask-bridge\\chrome-profile",
            ),
        ]);
        let parents = std::collections::HashMap::from([
            ("20728", "18000"),
            ("30000", "18000"),
            ("18000", "1"),
            ("15000", "1"),
        ]);

        let ask_pids = find_ask_chrome_owner_pids_with(
            &listeners,
            r"C:\Users\Chris\.config\ask-bridge\chrome-profile",
            |pid| commands.get(pid).map(|command| (*command).to_string()),
            |pid| parents.get(pid).map(|parent| (*parent).to_string()),
        );

        assert_eq!(ask_pids, vec!["18000".to_string()]);
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn parses_wmic_value_after_blank_lines() {
        let output = "CommandLine\r\n\r\n  chrome.exe --remote-debugging-port=9223  \r\n\r\n";

        assert_eq!(
            parse_wmic_column_value(output),
            Some("chrome.exe --remote-debugging-port=9223".to_string())
        );
    }

    #[test]
    fn finds_ask_chrome_owner_in_parent_process_chain() {
        let commands = std::collections::HashMap::from([
            ("100", "chrome.exe --type=utility"),
            (
                "50",
                "chrome.exe --remote-debugging-port=9223 --ask-bridge-instance",
            ),
        ]);
        let parents = std::collections::HashMap::from([("100", "50"), ("50", "1")]);

        let owner = find_ask_chrome_owner_pid_with(
            "100",
            "/tmp/ask-bridge/chrome-profile",
            |pid| commands.get(pid).map(|command| (*command).to_string()),
            |pid| parents.get(pid).map(|parent| (*parent).to_string()),
        );

        assert_eq!(owner, Some("50".to_string()));
    }

    #[test]
    fn rejects_process_chain_without_profile_or_marker() {
        let commands = std::collections::HashMap::from([
            ("100", "chrome.exe --type=utility"),
            ("50", "chrome.exe --remote-debugging-port=9223"),
        ]);
        let parents = std::collections::HashMap::from([("100", "50"), ("50", "1")]);

        let owner = find_ask_chrome_owner_pid_with(
            "100",
            "/tmp/ask-bridge/chrome-profile",
            |pid| commands.get(pid).map(|command| (*command).to_string()),
            |pid| parents.get(pid).map(|parent| (*parent).to_string()),
        );

        assert_eq!(owner, None);
    }
}

fn read_clipboard() -> Result<String, String> {
    let output = Command::new("pbpaste")
        .output()
        .map_err(|e| format!("Failed to run pbpaste: {}", e))?;

    if !output.status.success() {
        return Err(format!("pbpaste exited with status: {}", output.status));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn write_clipboard(content: &str) -> Result<(), String> {
    let mut child = Command::new("pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to run pbcopy: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(content.as_bytes())
            .map_err(|e| format!("Failed to write clipboard content: {}", e))?;
    }

    let status = child
        .wait()
        .map_err(|e| format!("Failed to wait for pbcopy: {}", e))?;

    if !status.success() {
        return Err(format!("pbcopy exited with status: {}", status));
    }

    Ok(())
}

fn click_latest_copy_button(config_path: &str, provider: Provider) -> Result<(), String> {
    let response_selector = serde_json::to_string(provider.latest_response_selector())
        .map_err(|e| format!("Failed to serialize response selector: {}", e))?;
    let script = r#"() => {
                const isVisible = (el) => {
                    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                };

                const labelOf = (el) => [
                    el.getAttribute('aria-label'),
                    el.getAttribute('title'),
                    el.getAttribute('data-testid'),
                    el.textContent
                ].filter(Boolean).join(' ');

                const isCopyButton = (el) => {
                    const label = labelOf(el);
                    return /copy|複製|复制|コピー|복사/i.test(label)
                        && !/prompt|提示詞|提示词|入力|table|表格|image|圖像|图像|圖片|图片/i.test(label);
                };
                const copyButtonScore = (el) => {
                    const label = labelOf(el);
                    if (!isCopyButton(el) || !isVisible(el)) return -1;
                    if (el.closest('pre, code, [class*="code"], [data-testid*="code"], [data-code-block]')) return -1;
                    if (el.closest('[data-message-author-role="user"], [data-content-search-unit-key$=":user"], [data-user-message-bubble]')) return -1;
                    if (/copy-turn-action-button/i.test(label)) return 100;
                    if (/response|回應|回答|reply/i.test(label)) return 90;
                    if (el.closest('model-response, response-container, [data-message-author-role="assistant"], .agent-turn, [data-is-streaming], .font-claude-response')) return 50;
                    return 10;
                };
                const messages = Array.from(document.querySelectorAll(__RESPONSE_SELECTOR__));
                const latest = messages[messages.length - 1];
                if (!latest) return { ok: false, reason: "No assistant message found" };

                if (__IS_GROK__) {
                    const turn = latest.closest('[id^="response-"]') || latest;
                    const responseCopyButton = Array.from(turn.querySelectorAll('button')).find((button) => {
                        const label = [button.getAttribute('aria-label'), button.getAttribute('title'), button.textContent]
                            .filter(Boolean).join(' ').trim();
                        return /^(copy response|複製回應|複製回复|复制回复)$/i.test(label);
                    });
                    if (responseCopyButton && isVisible(responseCopyButton)) {
                        responseCopyButton.click();
                        return { ok: true, label: labelOf(responseCopyButton) };
                    }
                    return { ok: false, reason: "Grok copy response button not found in latest turn" };
                }

                latest.scrollIntoView({ block: 'center', inline: 'nearest' });
                for (const type of ['pointerover', 'mouseover', 'mouseenter']) {
                    latest.dispatchEvent(new MouseEvent(type, { bubbles: true, view: window }));
                }

                const scopes = [
                    latest,
                    latest.closest('article'),
                    latest.closest('[data-testid^="conversation-turn"]'),
                    latest.parentElement,
                    latest.closest('[data-talvt-turn-state]'),
                    latest.closest('[data-content-search-turn-key]'),
                    latest.parentElement?.parentElement
                ].filter(Boolean);

                for (const scope of scopes) {
                    const buttons = Array.from(scope.querySelectorAll('button'));
                    const candidates = buttons
                        .map((button) => ({ button, score: copyButtonScore(button) }))
                        .filter((candidate) => candidate.score >= 0)
                        .sort((a, b) => b.score - a.score);
                    if (candidates.length > 0) {
                        const button = candidates[0].button;
                        button.click();
                        return { ok: true, label: labelOf(button) };
                    }
                }

                return { ok: false, reason: "Copy response button not found" };
            }"#
    .replace("__RESPONSE_SELECTOR__", &response_selector)
    .replace("__IS_GROK__", if provider == Provider::Grok { "true" } else { "false" });
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": script
        }),
    )?;

    let parsed = parse_script_result(&res)?;
    if parsed["ok"].as_bool().unwrap_or(false) {
        Ok(())
    } else {
        Err(parsed["reason"]
            .as_str()
            .unwrap_or("Failed to click copy response button")
            .to_string())
    }
}

fn wait_for_page_load(config_path: &str, provider: Provider, verbose: bool) -> Result<(), String> {
    if verbose {
        println!("Waiting for page readyState...");
    }

    // Phase 1: Wait for readyState complete or interactive
    let mut ready = false;
    for _ in 0..90 {
        let ready_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => document.readyState === 'complete' || document.readyState === 'interactive'"
            }),
        );

        if ready_res
            .and_then(|res| parse_script_result(&res))
            .map(|parsed| parsed.as_bool().unwrap_or(false))
            .unwrap_or(false)
        {
            ready = true;
            break;
        }

        thread::sleep(Duration::from_millis(500));
    }

    if !ready {
        return Err("Timeout waiting for page readyState to be loaded".to_string());
    }

    if verbose {
        println!("Waiting for {} page elements...", provider.display_name());
    }

    // Phase 2: Wait for key provider elements to render.
    for _ in 0..60 {
        let element_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": provider.ready_check_js()
            }),
        );

        if element_res
            .and_then(|res| parse_script_result(&res))
            .map(|parsed| parsed.as_bool().unwrap_or(false))
            .unwrap_or(false)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }

    if verbose {
        println!(
            "Warning: Timeout waiting for {} page elements. Proceeding anyway...",
            provider.display_name()
        );
    }
    Ok(())
}

fn open_url_tab(
    config_path: &str,
    provider: Provider,
    url: &str,
    headless: bool,
    verbose: bool,
) -> Result<(), String> {
    if verbose {
        println!("Opening URL: {}", url);
    }

    let list_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
    let text = list_res
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| format!("Invalid list_pages response structure: {:?}", list_res))?;

    let pages_before = parse_pages(text);
    let target_page_id = if pages_before.len() == 1
        && (pages_before[0].url == "about:blank"
            || pages_before[0].url.contains("new-tab-page")
            || pages_before[0].url.contains("chrome://welcome"))
    {
        call_mcp_tool(
            config_path,
            "navigate_page",
            serde_json::json!({
                "url": url
            }),
        )?;
        pages_before[0].id
    } else {
        call_mcp_tool(
            config_path,
            "new_page",
            serde_json::json!({
                "url": url
            }),
        )?;
        let refreshed_pages_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
        let refreshed_text = refreshed_pages_res
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|obj| obj.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                format!(
                    "Invalid refreshed list_pages response structure: {:?}",
                    refreshed_pages_res
                )
            })?;
        let refreshed_pages = parse_pages(refreshed_text);
        unique_new_page_id(&pages_before, &refreshed_pages)?
    };

    call_mcp_tool(
        config_path,
        "select_page",
        serde_json::json!({
            "pageId": target_page_id,
            "bringToFront": !headless
        }),
    )?;

    let page_provider = Provider::from_url(url).unwrap_or(provider);
    wait_for_page_load(config_path, page_provider, verbose)
}

fn copy_latest_markdown(config_path: &str, provider: Provider) -> Result<String, String> {
    match copy_latest_markdown_via_clipboard(config_path, provider) {
        Ok(content) if provider == Provider::ChatGpt => {
            // ChatGPT's copy button joins CodeMirror lines without newlines and
            // drops the language, so restore code blocks from the editor state.
            match read_latest_code_blocks(config_path, provider) {
                Ok(blocks) => Ok(repair_markdown_code_blocks(&content, &blocks)),
                Err(_) => Ok(content),
            }
        }
        Ok(content) => Ok(content),
        Err(_) => scrape_latest_markdown_from_dom(config_path, provider),
    }
}

/// Page-side helper that returns `{ lang, code }` for a ChatGPT
/// `[data-code-block]` element. CodeMirror only renders visible lines, so the
/// editor document is preferred over the rendered `.cm-line` elements.
const READ_CODE_BLOCK_JS: &str = r#"const readCodeBlock = (node) => {
            const editor = node.querySelector('.cm-content, [data-language]');
            // Background tabs may skip CodeMirror; the header still shows the language.
            const header = node.querySelector('[data-markdown-copy="exclude"]');
            const headerLang = header
                ? ((header.innerText || header.textContent || '').split('\n').map((line) => line.trim()).find(Boolean) || '')
                : '';
            const lang = ((editor && editor.getAttribute('data-language')) || headerLang).toLowerCase();
            const view = editor ? ((editor.cmTile && editor.cmTile.view) || (editor.cmView && editor.cmView.view)) : null;
            let code = '';
            try {
                code = view ? view.state.doc.toString() : '';
            } catch (e) {}
            if (!code && editor) {
                const lines = Array.from(editor.querySelectorAll('.cm-line'));
                code = lines.length > 0
                    ? lines.map((line) => line.textContent).join('\n')
                    : (editor.innerText || editor.textContent || '');
            }
            if (!code) {
                const codeEl = node.querySelector('pre, code');
                code = codeEl ? codeEl.textContent : (node.innerText || node.textContent || '');
            }
            return { lang, code: code.replace(/\n+$/, '') };
        };"#;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct CodeBlockSource {
    lang: String,
    code: String,
}

fn read_latest_code_blocks(
    config_path: &str,
    provider: Provider,
) -> Result<Vec<CodeBlockSource>, String> {
    let latest_selector = serde_json::to_string(provider.latest_response_selector())
        .map_err(|e| format!("Failed to serialize response selector: {}", e))?;
    let js = r#"() => {
        __READ_CODE_BLOCK__
        const messages = Array.from(document.querySelectorAll(__LATEST_SELECTOR__))
            .filter((el) => ((el.innerText || el.textContent || '').trim().length > 0));
        const latest = messages[messages.length - 1];
        if (!latest) return [];
        return Array.from(latest.querySelectorAll('[data-code-block]')).map(readCodeBlock);
    }"#
    .replace("__READ_CODE_BLOCK__", READ_CODE_BLOCK_JS)
    .replace("__LATEST_SELECTOR__", &latest_selector);

    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )?;
    let parsed = parse_script_result(&res)?;
    serde_json::from_value(parsed).map_err(|e| format!("Failed to parse code blocks: {}", e))
}

/// Returns `(fence_char, fence_len)` when `line` opens or closes a Markdown
/// fenced code block.
fn markdown_fence(line: &str) -> Option<(char, usize)> {
    let fence_char = line.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let fence_len = line.chars().take_while(|c| *c == fence_char).count();
    (fence_len >= 3).then_some((fence_char, fence_len))
}

/// Replaces the body of every fenced code block in `markdown` with the matching
/// entry of `blocks` (in document order). The Markdown is returned unchanged
/// when the number of fenced blocks differs, because the pairing would be
/// ambiguous.
fn repair_markdown_code_blocks(markdown: &str, blocks: &[CodeBlockSource]) -> String {
    struct Fence {
        open: usize,
        close: usize,
        indent: String,
        info: String,
    }

    let lines: Vec<&str> = markdown.split('\n').collect();
    let mut fences = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim_start();
        if let Some((fence_char, fence_len)) = markdown_fence(trimmed) {
            let close = (index + 1..lines.len()).find(|&candidate| {
                let candidate = lines[candidate].trim();
                markdown_fence(candidate).is_some_and(|(c, len)| {
                    c == fence_char && len >= fence_len && candidate.chars().all(|ch| ch == c)
                })
            });
            let Some(close) = close else { break };
            fences.push(Fence {
                open: index,
                close,
                indent: lines[index][..lines[index].len() - trimmed.len()].to_string(),
                info: trimmed[fence_len * fence_char.len_utf8()..]
                    .trim()
                    .to_string(),
            });
            index = close + 1;
            continue;
        }
        index += 1;
    }

    if fences.is_empty() || fences.len() != blocks.len() {
        return markdown.to_string();
    }

    let mut output: Vec<String> = Vec::with_capacity(lines.len());
    let mut cursor = 0;
    for (fence, block) in fences.iter().zip(blocks) {
        output.extend(
            lines[cursor..fence.open]
                .iter()
                .map(|line| line.to_string()),
        );

        let longest_backtick_run = block
            .code
            .split(|c| c != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        let fence_marker = "`".repeat(longest_backtick_run.max(2) + 1);
        let info = if fence.info.is_empty() {
            block.lang.as_str()
        } else {
            fence.info.as_str()
        };

        output.push(format!("{}{}{}", fence.indent, fence_marker, info));
        output.extend(
            block
                .code
                .split('\n')
                .map(|line| format!("{}{}", fence.indent, line)),
        );
        output.push(format!("{}{}", fence.indent, fence_marker));
        cursor = fence.close + 1;
    }
    output.extend(lines[cursor..].iter().map(|line| line.to_string()));
    output.join("\n")
}

fn copy_latest_markdown_via_clipboard(
    config_path: &str,
    provider: Provider,
) -> Result<String, String> {
    let clipboard_before = read_clipboard().unwrap_or_default();
    let sentinel = format!("__ASK_CHATGPT_COPY_PENDING_{}__", std::process::id());
    write_clipboard(&sentinel)?;

    // Click the copy button, retrying if the message or button is not found yet (due to asynchronous rendering of Single Page App)
    let mut click_err = None;
    for _ in 0..30 {
        match click_latest_copy_button(config_path, provider) {
            Ok(_) => {
                click_err = None;
                break;
            }
            Err(e) => {
                click_err = Some(e);
                thread::sleep(Duration::from_millis(500));
            }
        }
    }

    if let Some(err) = click_err {
        // Restore clipboard before returning error
        let _ = write_clipboard(&clipboard_before);
        return Err(format!("Error copying latest response Markdown: {}", err));
    }

    let mut copied_content = None;
    for _ in 0..30 {
        thread::sleep(Duration::from_millis(100));
        match read_clipboard() {
            Ok(content) if !content.trim().is_empty() && content != sentinel => {
                copied_content = Some(content);
                break;
            }
            _ => {}
        }
    }

    // Always restore the original clipboard
    let _ = write_clipboard(&clipboard_before);

    let content = copied_content
        .ok_or_else(|| "Timed out waiting for clipboard content after clicking copy".to_string())?;

    // Create a temporary file path
    let temp_path = std::env::temp_dir().join(format!("ask_chatgpt_{}.md", std::process::id()));

    // Write the copied content immediately to the temporary file
    std::fs::write(&temp_path, &content)
        .map_err(|e| format!("Failed to write to temporary file: {}", e))?;

    // Read the content back from the temporary file to output to the terminal
    let verified_content = std::fs::read_to_string(&temp_path)
        .map_err(|e| format!("Failed to read from temporary file: {}", e))?;

    // Clean up temporary file
    let _ = std::fs::remove_file(&temp_path);

    Ok(verified_content)
}

fn scrape_latest_markdown_from_dom(
    config_path: &str,
    provider: Provider,
) -> Result<String, String> {
    let latest_selector = serde_json::to_string(provider.latest_response_selector())
        .map_err(|e| format!("Failed to serialize response selector: {}", e))?;
    let content_selector = serde_json::to_string(provider.response_content_selector())
        .map_err(|e| format!("Failed to serialize response content selector: {}", e))?;
    let inspect_js = r#"() => {
        const latestSelector = __LATEST_SELECTOR__;
        const contentSelector = __CONTENT_SELECTOR__;
        const messages = Array.from(document.querySelectorAll(latestSelector))
            .filter((el) => ((el.innerText || el.textContent || '').trim().length > 0));
        const latest = messages[messages.length - 1];
        if (!latest) return 'No assistant message found';
        const turn = contentSelector ? (latest.querySelector(contentSelector) || latest) : latest;
        __READ_CODE_BLOCK__

        const elementToMarkdown = (element) => {
            let markdown = '';
            const processedSrcs = new Set();
            const walk = (node) => {
                if (node.nodeType === Node.TEXT_NODE) {
                    markdown += node.textContent;
                    return;
                }
                if (node.nodeType !== Node.ELEMENT_NODE) return;

                const tag = node.tagName.toLowerCase();
                
                const classText = Array.from(node.classList || []).join(' ');
                if (node.classList.contains('sr-only') ||
                    /screen-reader|visually-hidden|cdk-visually-hidden/.test(classText) ||
                    tag === 'button' || tag === 'style' || tag === 'script' ||
                    node.getAttribute('data-markdown-copy') === 'exclude') {
                    return;
                }

                // ChatGPT code blocks render as CodeMirror editors.
                if (node.hasAttribute('data-code-block')) {
                    const block = readCodeBlock(node);
                    markdown += '\n```' + block.lang + '\n' + block.code + '\n```\n';
                    return;
                }

                // Code blocks
                if (tag === 'pre') {
                    const codeEl = node.querySelector('code');
                    const langClass = codeEl ? Array.from(codeEl.classList).find(c => c.startsWith('language-')) : '';
                    const lang = langClass ? langClass.replace('language-', '') : '';
                    const codeText = codeEl ? codeEl.textContent : node.textContent;
                    markdown += '\n```' + lang + '\n' + codeText + '\n```\n';
                    return;
                }

                // Inline code
                if (tag === 'code') {
                    if (!node.closest('pre')) {
                        markdown += '`' + node.textContent + '`';
                        return;
                    }
                }

                // Bold
                if (tag === 'strong' || tag === 'b') {
                    markdown += '**';
                    for (const child of node.childNodes) walk(child);
                    markdown += '**';
                    return;
                }

                // Italics
                if (tag === 'em' || tag === 'i') {
                    markdown += '*';
                    for (const child of node.childNodes) walk(child);
                    markdown += '*';
                    return;
                }

                // Links
                if (tag === 'a') {
                    const href = node.getAttribute('href') || '';
                    const text = node.textContent || '';
                    if (href && text) {
                        markdown += '[' + text + '](' + href + ')';
                        return;
                    }
                }

                // Paragraphs, headers, list items
                if (tag === 'p') markdown += '\n';
                if (tag === 'br') markdown += '\n';
                if (tag === 'h1') markdown += '\n# ';
                if (tag === 'h2') markdown += '\n## ';
                if (tag === 'h3') markdown += '\n### ';
                if (tag === 'h4') markdown += '\n#### ';
                if (tag === 'h5') markdown += '\n##### ';
                if (tag === 'h6') markdown += '\n###### ';
                if (tag === 'li') markdown += '\n* ';

                // Images
                if (tag === 'img') {
                    const src = node.getAttribute('src') || '';
                    const alt = node.getAttribute('alt') || 'image';
                    if (src && !src.includes('avatar') && !src.includes('profile')) {
                        if (processedSrcs.has(src)) return;
                        processedSrcs.add(src);
                        markdown += '\n![' + alt + '](' + src + ')\n';
                        return;
                    }
                }

                for (const child of node.childNodes) {
                    walk(child);
                }

                if (['p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'li'].includes(tag)) {
                    markdown += '\n';
                }
            };

            walk(element);
            return markdown.trim().replace(/\n{3,}/g, '\n\n');
        };
        
        return elementToMarkdown(turn);
    }"#
    .replace("__READ_CODE_BLOCK__", READ_CODE_BLOCK_JS)
    .replace("__LATEST_SELECTOR__", &latest_selector)
    .replace("__CONTENT_SELECTOR__", &content_selector);

    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": inspect_js
        }),
    )?;

    let val = parse_script_result(&res)?;
    let content = val
        .as_str()
        .ok_or_else(|| "DOM scraper returned non-string result".to_string())?
        .to_string();

    if content == "No assistant message found" {
        return Err(format!(
            "No assistant message found on {} page",
            provider.display_name()
        ));
    }

    Ok(content)
}

#[derive(Debug, PartialEq)]
struct ImageScanResult {
    images: Vec<Value>,
    should_retry: bool,
}

#[derive(Default)]
struct ChatGptImageResponseState {
    seen: bool,
}

impl ChatGptImageResponseState {
    fn observe(&mut self, response: &Value) {
        self.seen |= response["isNew"].as_bool() == Some(true)
            && (response["imageProgressMarkerPresent"].as_bool() == Some(true)
                || response["imageCandidateCount"].as_u64().unwrap_or(0) > 0);
    }

    fn ensure_completed(&self, finished: bool) -> Result<(), String> {
        if self.seen && !finished {
            return Err("Timed out waiting for ChatGPT image generation to complete".to_string());
        }
        Ok(())
    }
}

const IMAGE_SCAN_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const IMAGE_SCAN_POLL_INTERVAL: Duration = Duration::from_millis(100);
const IMAGE_SCAN_MAX_WAIT: Duration = Duration::from_secs(15);

fn wait_for_images<F>(
    timeout: Duration,
    retry_interval: Duration,
    mut scan: F,
) -> Result<Vec<Value>, String>
where
    F: FnMut(Duration) -> Result<ImageScanResult, String>,
{
    let started_at = Instant::now();

    loop {
        // Always inspect once, even if copying the final response used the
        // remaining budget: a text-only response has no image to wait for.
        let remaining = timeout.saturating_sub(started_at.elapsed());
        let result = scan(remaining)?;
        if !result.images.is_empty() || !result.should_retry {
            return Ok(result.images);
        }

        let remaining = timeout.saturating_sub(started_at.elapsed());
        if remaining.is_zero() {
            return Err("Timed out waiting for generated images to become ready".to_string());
        }

        thread::sleep(std::cmp::min(retry_interval, remaining));
    }
}

fn build_image_scan_script(
    latest_selector: &str,
    assistant_selector: &str,
    initial_assistant_count: Option<usize>,
    stop_selectors: &str,
    image_wait_timeout: Duration,
    chatgpt_progress: bool,
) -> String {
    let image_wait_timeout_ms = image_wait_timeout.as_millis().min(10_000);
    let initial_assistant_count = initial_assistant_count
        .map(|count| count.to_string())
        .unwrap_or_else(|| "null".to_string());
    let image_progress_helper = include_str!("image-progress.cjs");
    r###"() => {
                const imageScanDeadline = performance.now() + __IMAGE_WAIT_TIMEOUT_MS__;
                window.__downloaded_images_status = "pending";
                window.__downloaded_images = null;
                (async () => {
                    try {
                        __IMAGE_PROGRESS_HELPER__
                        const progressOptions = {
                            assistantSelector: __ASSISTANT_SELECTOR__,
                            latestSelector: __LATEST_SELECTOR__,
                            initialAssistantCount: __INITIAL_ASSISTANT_COUNT__
                        };
                        const progress = __CHATGPT_PROGRESS__
                            ? globalThis.AskBridgeImageProgress.inspectActiveImageProgress(progressOptions)
                            : {
                                hasTurn: true,
                                isNew: true,
                                markerPresent: false,
                                progress: null,
                                progressState: 'none',
                                candidateCount: 0,
                                readyCount: 0,
                                allReady: false,
                                hasImageHint: false
                            };
                        const latestMessage = __CHATGPT_PROGRESS__
                            ? globalThis.AskBridgeImageProgress.findActiveTurn(progressOptions)
                            : (() => {
                                const messages = document.querySelectorAll(__LATEST_SELECTOR__);
                                return messages[messages.length - 1];
                            })();
                        if (!latestMessage) {
                            window.__downloaded_images = { images: [], shouldRetry: false };
                            window.__downloaded_images_status = "success";
                            return;
                        }

                        const responseText = (latestMessage.innerText || latestMessage.textContent || '').trim();
                        const candidateImgs = globalThis.AskBridgeImageProgress.collectImageCandidates(latestMessage);
                        // The retry hint must come from the *filtered* candidates,
                        // not from every <img> in the reply: citation favicons and
                        // source cards are <img> elements too, and counting them
                        // made text replies scan until the whole timeout (issue #35).
                        // Generic [class*="image"] markers are likewise excluded:
                        // citation cards and toolbars match them without any
                        // generated image being present. Real generation signals
                        // remain covered: filtered candidates, ChatGPT's
                        // image-gen hint selectors / progress marker, and an
                        // empty response text (image-only replies).
                        const hasImageHint = candidateImgs.length > 0 ||
                            responseText.length === 0 ||
                            (__CHATGPT_PROGRESS__
                                ? progress.hasImageHint || progress.markerPresent
                                : false);
                        const stopSelectors = __STOP_SELECTORS__;
                        const isVisible = (el) => {
                            if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                            const style = window.getComputedStyle(el);
                            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                            const rect = el.getBoundingClientRect();
                            return rect.width > 0 && rect.height > 0;
                        };
                        const stopButton = stopSelectors
                            .map((selector) => document.querySelector(selector))
                            .find(isVisible);
                        const generationActive = __CHATGPT_PROGRESS__ && Boolean(stopButton);
                        const progressPending = __CHATGPT_PROGRESS__ && progress.markerPresent &&
                            (progress.progress == null || progress.progress < 100);
                        const progressAt100 = __CHATGPT_PROGRESS__ &&
                            progress.markerPresent && progress.progress === 100;

                        const imagesData = [];
                        const waitForImage = (img) => new Promise((resolve) => {
                            let settled = false;
                            let timeoutId;
                            const finish = () => {
                                if (settled) return;
                                settled = true;
                                clearTimeout(timeoutId);
                                img.removeEventListener('load', finish);
                                img.removeEventListener('error', finish);
                                resolve();
                            };
                            img.addEventListener('load', finish, { once: true });
                            img.addEventListener('error', finish, { once: true });
                            const remainingMs = Math.max(0, imageScanDeadline - performance.now());
                            timeoutId = setTimeout(finish, Math.min(10000, remainingMs));
                            if (img.complete && img.naturalWidth > 0) finish();
                        });
                        // A visible stop control means the current response is still
                        // generating. Do not fetch or return a preview image while it
                        // is present, even if the image element already reports ready.
                        if (!generationActive && !progressPending) {
                            for (let i = 0; i < candidateImgs.length; i++) {
                                const img = candidateImgs[i];
                                try {
                                    if (!img.complete || img.naturalWidth === 0) {
                                        await waitForImage(img);
                                    }
                                    if (!img.complete || img.naturalWidth === 0) continue;

                                    let dataUrl = "";
                                    const src = globalThis.AskBridgeImageProgress.imageSource(img);
                                    if (src.startsWith('data:image/')) {
                                        dataUrl = src;
                                    } else {
                                        try {
                                            const response = await fetch(src);
                                            if (!response.ok) throw new Error('image fetch returned ' + response.status);
                                            const blob = await response.blob();
                                            dataUrl = await new Promise((resolve, reject) => {
                                                const reader = new FileReader();
                                                reader.onloadend = () => resolve(reader.result);
                                                reader.onerror = reject;
                                                reader.readAsDataURL(blob);
                                            });
                                        } catch (fetchErr) {
                                            const canvas = document.createElement('canvas');
                                            canvas.width = img.naturalWidth || img.width || 512;
                                            canvas.height = img.naturalHeight || img.height || 512;
                                            const ctx = canvas.getContext('2d');
                                            if (!ctx) continue;
                                            ctx.drawImage(img, 0, 0);
                                            dataUrl = canvas.toDataURL('image/png');
                                        }
                                    }

                                    if (dataUrl && dataUrl.startsWith('data:image/')) {
                                        imagesData.push({
                                            index: i,
                                            src: src,
                                            alt: img.alt || "",
                                            dataUrl: dataUrl
                                        });
                                    }
                                } catch (err) {
                                    // The next scan can retry a transiently unavailable image.
                                }
                            }
                        }

                        const allImagesReady = candidateImgs.length > 0 &&
                            candidateImgs.every((img) =>
                                globalThis.AskBridgeImageProgress.isImageLoadReady(img)
                            );
                        const decision = globalThis.AskBridgeImageProgress.imageScanDecision({
                            generationActive,
                            progress,
                            candidateCount: candidateImgs.length,
                            imageCount: imagesData.length,
                            allImagesReady,
                            hasImageHint,
                            chatgptProgress: __CHATGPT_PROGRESS__
                        });
                        window.__downloaded_images = {
                            images: decision.canReturnImages ? imagesData : [],
                            shouldRetry: decision.shouldRetry,
                            progress: progress.progress,
                            markerPresent: progress.markerPresent,
                            generationActive: generationActive,
                            candidateCount: candidateImgs.length,
                            readyCount: candidateImgs.filter((img) =>
                                globalThis.AskBridgeImageProgress.isImageLoadReady(img)
                            ).length
                        };
                        window.__downloaded_images_status = "success";
                    } catch (e) {
                        window.__downloaded_images_status = "error: " + e.message;
                    }
                })();
                return { ok: true };
            }"###
    .replace("__IMAGE_WAIT_TIMEOUT_MS__", &image_wait_timeout_ms.to_string())
    .replace("__IMAGE_PROGRESS_HELPER__", image_progress_helper)
    .replace("__LATEST_SELECTOR__", latest_selector)
    .replace("__ASSISTANT_SELECTOR__", assistant_selector)
    .replace("__INITIAL_ASSISTANT_COUNT__", &initial_assistant_count)
    .replace("__STOP_SELECTORS__", stop_selectors)
    .replace("__CHATGPT_PROGRESS__", if chatgpt_progress { "true" } else { "false" })
}

/// Reports an image download failure. When the user explicitly requested
/// image output (`-i`/`--image-output`), the images are part of the requested
/// result, so the failure is fatal. Otherwise the Markdown reply is the
/// result, and a failed image scan only earns a warning (issue #35).
fn report_image_download_error(error: &str, image_output_requested: bool) {
    if image_output_requested {
        eprintln!("Error downloading images: {}", error);
        std::process::exit(1);
    }
    eprintln!("Warning: Failed to download generated images: {}", error);
}

fn download_images_from_latest_message(
    config_path: &str,
    provider: Provider,
    image_output: Option<&str>,
    image_wait_timeout: Duration,
    initial_assistant_count: Option<usize>,
    verbose: bool,
) -> Result<(), String> {
    if verbose {
        println!("Checking for generated images in the latest assistant response...");
    }
    let latest_selector = serde_json::to_string(provider.latest_response_selector())
        .map_err(|e| format!("Failed to serialize response selector: {}", e))?;
    let assistant_selector = serde_json::to_string(provider.assistant_selector())
        .map_err(|e| format!("Failed to serialize assistant selector: {}", e))?;
    let mut scan_images_once = |scan_timeout: Duration| -> Result<ImageScanResult, String> {
        let scan_timeout = std::cmp::min(scan_timeout, IMAGE_SCAN_MAX_WAIT);
        let image_scan_js = build_image_scan_script(
            &latest_selector,
            &assistant_selector,
            initial_assistant_count,
            provider.stop_button_selectors_json(),
            scan_timeout,
            provider == Provider::ChatGpt,
        );
        let start_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": &image_scan_js
            }),
        )?;

        let start_parsed = parse_script_result(&start_res)?;
        if !start_parsed["ok"].as_bool().unwrap_or(false) {
            return Err("Failed to initiate image scanning script".to_string());
        }

        let scan_started_at = Instant::now();
        let mut wait_cycles = 0;
        let mut status = String::from("pending");
        while status == "pending" && wait_cycles < 150 {
            let check_res = call_mcp_tool(
                config_path,
                "evaluate_script",
                serde_json::json!({
                    "function": "() => window.__downloaded_images_status || 'pending'"
                }),
            )?;
            if let Some(s) = parse_script_result(&check_res)
                .ok()
                .and_then(|p| p.as_str().map(|str_ref| str_ref.to_string()))
            {
                status = s;
            }
            wait_cycles += 1;

            if status != "pending" {
                break;
            }

            let remaining = scan_timeout.saturating_sub(scan_started_at.elapsed());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(std::cmp::min(IMAGE_SCAN_POLL_INTERVAL, remaining));
        }

        if status.starts_with("error:") {
            return Err(format!("Image scanning failed: {}", status));
        }

        if status == "pending" {
            return Err("Timed out waiting for images to download in browser".to_string());
        }

        let get_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": r#"() => {
                    const res = window.__downloaded_images || { images: [], shouldRetry: false };
                    delete window.__downloaded_images;
                    delete window.__downloaded_images_status;
                    return res;
                }"#
            }),
        )?;

        let parsed = parse_script_result(&get_res)?;
        let images = parsed
            .get("images")
            .and_then(|value| value.as_array())
            .cloned()
            .ok_or_else(|| "Image scan returned an invalid image list".to_string())?;
        let should_retry = parsed
            .get("shouldRetry")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);

        Ok(ImageScanResult {
            images,
            should_retry,
        })
    };

    let images = wait_for_images(
        image_wait_timeout,
        IMAGE_SCAN_RETRY_INTERVAL,
        &mut scan_images_once,
    )?;

    if images.is_empty() {
        if verbose {
            println!("No generated images found in the latest response.");
        }
        return Ok(());
    }

    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let total = images.len();
    for (idx, img) in images.iter().enumerate() {
        let data_url = match img["dataUrl"].as_str() {
            Some(s) => s,
            None => continue,
        };

        let parts: Vec<&str> = data_url.splitn(2, ',').collect();
        if parts.len() != 2 {
            continue;
        }

        let header = parts[0];
        let base64_data = parts[1];

        let ext = if header.contains("image/png") {
            "png"
        } else if header.contains("image/jpeg") || header.contains("image/jpg") {
            "jpg"
        } else if header.contains("image/webp") {
            "webp"
        } else {
            "png"
        };

        let decoded = general_purpose::STANDARD
            .decode(base64_data)
            .map_err(|e| format!("Failed to decode base64 data: {}", e))?;

        let file_path = match image_output {
            Some(output_str) => {
                let path = std::path::Path::new(output_str);
                let is_dir = path.is_dir()
                    || output_str.ends_with('/')
                    || output_str.ends_with('\\')
                    || path.extension().is_none();

                if is_dir {
                    std::fs::create_dir_all(path)
                        .map_err(|e| format!("Failed to create directory {:?}: {}", path, e))?;
                    path.join(format!("generated_{}_{}.{}", epoch, idx, ext))
                } else {
                    let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            format!("Failed to create parent directory {:?}: {}", parent, e)
                        })?;
                    }
                    let file_stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| "Invalid file name".to_string())?;
                    let file_ext = path.extension().and_then(|e| e.to_str()).unwrap_or(ext);

                    if total <= 1 {
                        parent.join(format!("{}.{}", file_stem, file_ext))
                    } else {
                        parent.join(format!("{}_{}.{}", file_stem, idx + 1, file_ext))
                    }
                }
            }
            None => {
                std::fs::create_dir_all("target")
                    .map_err(|e| format!("Failed to create target/ directory: {}", e))?;
                std::path::PathBuf::from(format!("target/generated_{}_{}.{}", epoch, idx, ext))
            }
        };

        std::fs::write(&file_path, decoded)
            .map_err(|e| format!("Failed to write image file {:?}: {}", file_path, e))?;

        println!(
            "Downloaded and saved generated image to: {}",
            file_path.to_string_lossy()
        );
    }

    Ok(())
}

/// Display an image in the terminal using kitty's icat protocol.
/// Silently skips if kitty icat is not available.
fn display_image_in_terminal(image_path: &str) {
    let _ = Command::new("kitty").args(["icat", image_path]).status();
}

fn wait_for_attachment_indicator(
    config_path: &str,
    provider: Provider,
    path: &str,
    verbose: bool,
) -> Result<(), String> {
    let file_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    let file_stem = Path::new(path)
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or(file_name);
    let file_name_json = serde_json::to_string(file_name)
        .map_err(|e| format!("Failed to serialize file name: {}", e))?;
    let file_stem_json = serde_json::to_string(file_stem)
        .map_err(|e| format!("Failed to serialize file stem: {}", e))?;
    let js = r#"() => {
            const fileName = __FILE_NAME__;
            const fileStem = __FILE_STEM__;
            const text = document.body.innerText || '';
            return text.includes(fileName) || text.includes(fileStem);
        }"#
    .replace("__FILE_NAME__", &file_name_json)
    .replace("__FILE_STEM__", &file_stem_json);

    for _ in 0..30 {
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": js }),
        )?;
        if parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_bool())
            .unwrap_or(false)
        {
            if verbose {
                println!(
                    "{} accepted attachment '{}'",
                    provider.display_name(),
                    file_name
                );
            }
            return Ok(());
        }
        thread::sleep(Duration::from_millis(500));
    }

    Err(format!(
        "Timed out waiting for {} to show attachment '{}'",
        provider.display_name(),
        file_name
    ))
}

fn composer_attachment_names_js() -> &'static str {
    r#"() => {
        const composerSelectors = __COMPOSER_SELECTORS__;
        const isVisible = (el) => {
            if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
            const style = window.getComputedStyle(el);
            if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
            const rect = el.getBoundingClientRect();
            return rect.width > 0 && rect.height > 0;
        };
        __VISIBLE_COMPOSER_LOOKUP__
        const composer = findVisibleComposer(composerSelectors);
        const container = composer && composer.closest('.query-bar');
        if (!container) return null;
        const current = Array.from(container.querySelectorAll('[role="list"] > [role="listitem"]'))
            .map((item) => (item.innerText || item.textContent || '').trim())
            .filter(Boolean);
        return {
            baseline: window.__grok_attachment_baseline,
            current
        };
    }"#
}

fn attachment_names_cover_expected(expected: &[String], actual: &[String]) -> bool {
    let mut remaining = actual.to_vec();
    expected.iter().all(|expected_name| {
        if let Some(index) = remaining
            .iter()
            .position(|actual_name| actual_name == expected_name)
        {
            remaining.remove(index);
            true
        } else {
            false
        }
    })
}

fn wait_for_grok_attachments(
    config_path: &str,
    image_paths: &[String],
    verbose: bool,
) -> Result<(), String> {
    let expected_names = image_paths
        .iter()
        .map(|path| {
            Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "Could not read image filename from '{}': invalid path",
                        path
                    )
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut required_names = expected_names.clone();
    let js = composer_attachment_names_js()
        .replace(
            "__COMPOSER_SELECTORS__",
            &Provider::Grok.composer_selectors_json(),
        )
        .replace("__VISIBLE_COMPOSER_LOOKUP__", visible_composer_lookup_js());

    for _ in 0..30 {
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": js }),
        )?;
        let snapshot = parse_script_result(&check_res).ok();
        let baseline_names = snapshot
            .as_ref()
            .and_then(|parsed| parsed.get("baseline"))
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            });
        let actual_names = snapshot
            .as_ref()
            .and_then(|parsed| parsed.get("current"))
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            });

        if let Some(baseline_names) = baseline_names {
            required_names.clone_from(&baseline_names);
            required_names.extend(expected_names.iter().cloned());
        } else {
            return Err("Could not read Grok's pre-upload composer attachment list".to_string());
        }

        if let Some(actual_names) = actual_names
            && attachment_names_cover_expected(&required_names, &actual_names)
        {
            if verbose {
                for file_name in &expected_names {
                    println!("Grok accepted attachment '{}'", file_name);
                }
            }
            return Ok(());
        }
        thread::sleep(Duration::from_millis(500));
    }

    Err(
        "Timed out waiting for Grok to show every requested image attachment by exact filename"
            .to_string(),
    )
}

fn upload_attachments_via_file_chooser(
    config_path: &str,
    provider: Provider,
    image_paths: &[String],
    file_paths: &[String],
    verbose: bool,
) -> Result<(), String> {
    for (path, verify_filename) in image_paths
        .iter()
        .map(|path| (path, false))
        .chain(file_paths.iter().map(|path| (path, true)))
    {
        let canonical_path = std::fs::canonicalize(path)
            .map_err(|e| format!("Failed to resolve file '{}': {}", path, e))?;
        let file_path = canonical_path.to_string_lossy().to_string();

        let snapshot = take_snapshot_text(config_path)?;
        let menu_uid = match provider {
            Provider::Gemini => {
                find_snapshot_uid(&snapshot, &["上傳與工具"], &["更多", "雲端", "drive"])
                    .or_else(|| find_snapshot_uid(&snapshot, &["upload"], &["drive"]))
            }
            Provider::ChatGpt => find_snapshot_uid(&snapshot, &["attach"], &["settings", "menu"]),
            Provider::Claude => find_snapshot_uid(&snapshot, &["attach"], &["settings", "menu"])
                .or_else(|| find_snapshot_uid(&snapshot, &["upload"], &["drive"])),
            Provider::Grok => None,
        }
        .ok_or_else(|| {
            format!(
                "Could not find {} upload menu in page snapshot",
                provider.display_name()
            )
        })?;

        call_mcp_tool(
            config_path,
            "click",
            serde_json::json!({
                "uid": menu_uid,
                "includeSnapshot": false
            }),
        )?;
        thread::sleep(Duration::from_millis(500));

        let snapshot = take_snapshot_text(config_path)?;
        let upload_uid = match provider {
            Provider::Gemini => find_snapshot_uid(&snapshot, &["上傳檔案"], &["雲端", "drive"])
                .or_else(|| find_snapshot_uid(&snapshot, &["upload", "file"], &["drive"])),
            Provider::ChatGpt => find_snapshot_uid(&snapshot, &["file"], &["drive", "connect"]),
            Provider::Claude => {
                find_snapshot_uid(&snapshot, &["upload", "file"], &["drive", "connect"])
                    .or_else(|| find_snapshot_uid(&snapshot, &["file"], &["drive", "connect"]))
            }
            Provider::Grok => None,
        }
        .unwrap_or_else(|| menu_uid.clone());

        if verbose {
            println!(
                "Uploading attachment '{}' to {}...",
                file_path,
                provider.display_name()
            );
        }
        call_mcp_tool(
            config_path,
            "upload_file",
            serde_json::json!({
                "uid": upload_uid,
                "filePath": file_path,
                "includeSnapshot": false
            }),
        )?;
        if verify_filename {
            wait_for_attachment_indicator(config_path, provider, path, verbose)?;
        } else {
            thread::sleep(Duration::from_millis(800));
        }
    }

    Ok(())
}

/// Map a file extension to a MIME type. Covers common image and document formats.
/// `ext` is expected to already be lowercased by the caller.
fn mime_type_for_extension(ext: &str) -> &'static str {
    match ext {
        // Images
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        // Documents
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "rtf" => "application/rtf",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "json" => "application/json",
        "yaml" | "yml" => "text/yaml",
        "ts" => "text/typescript",
        "tsx" => "text/typescript",
        "js" | "mjs" | "cjs" => "text/javascript",
        "jsx" => "text/javascript",
        "css" => "text/css",
        "py" => "text/x-python",
        "rb" => "text/x-ruby",
        "go" => "text/x-go",
        "rs" => "text/x-rust",
        "java" => "text/x-java",
        "kt" => "text/x-kotlin",
        "c" => "text/x-c",
        "h" => "text/x-c",
        "cpp" | "cc" | "cxx" => "text/x-c++",
        "hpp" => "text/x-c++",
        "cs" => "text/x-csharp",
        "swift" => "text/x-swift",
        "php" => "text/x-php",
        "sh" => "application/x-sh",
        "bash" => "application/x-sh",
        "zsh" => "application/x-sh",
        "sql" => "application/sql",
        "toml" => "application/toml",
        "ini" => "text/plain",
        "log" => "text/plain",
        // Archives
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",
        "tar" => "application/x-tar",
        "bz2" => "application/x-bzip2",
        "7z" => "application/x-7z-compressed",
        // Audio
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        // Video
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

/// Upload local image and/or document files to the provider prompt composer using the
/// best available provider-specific upload mechanism.
/// Returns an error string if any attachment fails to upload.
fn upload_attachments_to_provider(
    config_path: &str,
    provider: Provider,
    image_paths: &[String],
    file_paths: &[String],
    verbose: bool,
) -> Result<(), String> {
    let total = image_paths.len() + file_paths.len();
    if total == 0 {
        return Ok(());
    }

    let data_transfer_image_paths: &[String] = if provider == Provider::Gemini
        && !image_paths.is_empty()
    {
        match upload_attachments_via_file_chooser(config_path, provider, image_paths, &[], verbose)
        {
            Ok(()) => &[],
            Err(e) => {
                if verbose {
                    eprintln!(
                        "Warning: {} image file chooser upload failed, trying DataTransfer fallback: {}",
                        provider.display_name(),
                        e
                    );
                }
                image_paths
            }
        }
    } else {
        image_paths
    };

    let data_transfer_total = data_transfer_image_paths.len() + file_paths.len();
    if data_transfer_total == 0 {
        return Ok(());
    }

    if verbose {
        println!(
            "Attaching {} attachment(s) ({} image(s), {} file(s)) to the prompt...",
            data_transfer_total,
            data_transfer_image_paths.len(),
            file_paths.len()
        );
    }

    // Build a JSON array of { name, mime, base64 } objects. Images first, then other files.
    // We pass raw base64 + mime and decode in JS to avoid `fetch(data:...)` which ChatGPT's
    // Content-Security-Policy blocks (results in "Failed to fetch").
    let mut files_json = Vec::new();
    for path in data_transfer_image_paths.iter().chain(file_paths.iter()) {
        let bytes =
            std::fs::read(path).map_err(|e| format!("Failed to read file '{}': {}", path, e))?;
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let mime = mime_type_for_extension(&ext);
        let b64 = general_purpose::STANDARD.encode(&bytes);
        let file_name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_string();
        files_json.push(serde_json::json!({
            "name": file_name,
            "mime": mime,
            "base64": b64
        }));
    }

    let files_json_str = serde_json::to_string(&files_json)
        .map_err(|e| format!("Failed to serialize attachment data: {}", e))?;
    let composer_selectors = provider.composer_selectors_json();
    let grok_attachment_baseline_capture = if provider == Provider::Grok {
        "            const grokComposer = el.closest('.query-bar');\n\
            if (!grokComposer) {\n\
                window.__upload_images_status = 'error: Grok composer attachment list not found';\n\
                return;\n\
            }\n\
            window.__grok_attachment_baseline = Array.from(grokComposer.querySelectorAll('[role=\"list\"] > [role=\"listitem\"]'))\n\
                .map((item) => (item.innerText || item.textContent || '').trim())\n\
                .filter(Boolean);\n"
    } else {
        ""
    };
    // Build JS without raw strings to avoid r#"..."# termination conflicts
    let js = "() => {\n".to_string()
        + "    window.__upload_images_status = 'pending';\n"
        + "    (async () => {\n"
        + "        try {\n"
        + &format!("            const filesData = {};\n", files_json_str)
        + "            const decodeB64 = (b64) => {\n"
        + "                const bin = atob(b64);\n"
        + "                const len = bin.length;\n"
        + "                const bytes = new Uint8Array(len);\n"
        + "                for (let i = 0; i < len; i++) bytes[i] = bin.charCodeAt(i);\n"
        + "                return bytes;\n"
        + "            };\n"
        + "            const fileObjects = filesData.map((f) => {\n"
        + "                const bytes = decodeB64(f.base64);\n"
        + "                const blob = new Blob([bytes], { type: f.mime || 'application/octet-stream' });\n"
        + "                return new File([blob], f.name, { type: blob.type });\n"
        + "            });\n"
        + &format!(
            "            const composerSelectors = {};\n",
            composer_selectors
        )
        + "            const isVisible = (el) => {\n"
        + "                if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;\n"
        + "                const style = window.getComputedStyle(el);\n"
        + "                if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;\n"
        + "                const rect = el.getBoundingClientRect();\n"
        + "                return rect.width > 0 && rect.height > 0;\n"
        + "            };\n"
        + "            __VISIBLE_COMPOSER_LOOKUP__\n"
        + "            const el = findVisibleComposer(composerSelectors);\n"
        + "            if (!el) {\n"
        + "                window.__upload_images_status = 'error: composer not found';\n"
        + "                return;\n"
        + "            }\n"
        + grok_attachment_baseline_capture
        + "            el.focus();\n"
        + "            const fileInputs = Array.from(document.querySelectorAll('input[type=\"file\"]'));\n"
        + "            // Pick the file input whose `accept` attribute covers every attached file.\n"
        + "            // An input accepts a file when accept is empty, contains `*/*` or a matching\n"
        + "            // wildcard (e.g. `image/*`), or lists the file's exact MIME type.\n"
        + "            const accepts = (input, file) => {\n"
        + "                const acc = (input.getAttribute('accept') || '').trim();\n"
        + "                if (!acc) return true;\n"
        + "                const parts = acc.split(',').map(s => s.trim().toLowerCase()).filter(Boolean);\n"
        + "                const mime = (file.type || '').toLowerCase();\n"
        + "                const top = mime.split('/')[0];\n"
        + "                return parts.some(p => p === '*/*' || p === mime || (p.endsWith('/*') && top && p === top + '/*'));\n"
        + "            };\n"
        + "            const fileInput = fileInputs.find(i => fileObjects.every(f => accepts(i, f)))\n"
        + "                || fileInputs.find(i => !i.getAttribute('accept'))\n"
        + "                || fileInputs[0];\n"
        + "            if (fileInput) {\n"
        + "                const dt = new DataTransfer();\n"
        + "                for (const f of fileObjects) dt.items.add(f);\n"
        + "                fileInput.files = dt.files;\n"
        + "                fileInput.dispatchEvent(new Event('change', { bubbles: true }));\n"
        + "                window.__upload_images_status = 'success:file-input';\n"
        + "                return;\n"
        + "            }\n"
        + "            const dt = new DataTransfer();\n"
        + "            for (const f of fileObjects) dt.items.add(f);\n"
        + "            const targets = [el, el.closest('form'), document.querySelector('main'), document.body].filter(Boolean);\n"
        + "            for (const target of targets) {\n"
        + "                for (const type of ['dragenter', 'dragover', 'drop']) {\n"
        + "                    target.dispatchEvent(new DragEvent(type, {\n"
        + "                        bubbles: true, cancelable: true, dataTransfer: dt\n"
        + "                    }));\n"
        + "                }\n"
        + "            }\n"
        + "            const pasteEvent = new ClipboardEvent('paste', {\n"
        + "                bubbles: true, cancelable: true, clipboardData: dt\n"
        + "            });\n"
        + "            el.dispatchEvent(pasteEvent);\n"
        + "            window.__upload_images_status = 'success:drop';\n"
        + "        } catch (e) {\n"
        + "            window.__upload_images_status = 'error: ' + e.message;\n"
        + "        }\n"
        + "    })();\n"
        + "    return true;\n"
        + "}";
    let js = js.replace("__VISIBLE_COMPOSER_LOOKUP__", visible_composer_lookup_js());

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )?;

    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate attachment upload script".to_string());
    }

    // Poll for completion. Allow up to ~60s for large document uploads.
    let mut wait_cycles = 0;
    let mut status = String::from("pending");
    while status == "pending" && wait_cycles < 300 {
        thread::sleep(Duration::from_millis(200));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": "() => window.__upload_images_status || 'pending'" }),
        )?;
        if let Some(s) = parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_str().map(|r| r.to_string()))
        {
            status = s;
        }
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return Err(format!("Attachment upload failed: {}", status));
    }
    if status == "pending" {
        return Err("Timed out waiting for attachments to upload".to_string());
    }

    if verbose {
        println!("Attachments attached successfully ({})", status);
    }

    // Give the UI a moment to render the attachments before typing the prompt
    thread::sleep(Duration::from_millis(800));

    if provider == Provider::Grok {
        // Require the visible composer to show every new image chip after upload.
        // The pre-upload list prevents stale chips with the same name from passing.
        wait_for_grok_attachments(config_path, image_paths, verbose)?;
    } else if provider == Provider::Gemini {
        // Gemini renders image attachments as thumbnails without a stable filename in
        // the accessible text. Text/document chips do expose their filename, so keep
        // the stricter post-upload check for `--file` attachments only.
        for path in file_paths {
            if let Err(e) = wait_for_attachment_indicator(config_path, provider, path, verbose) {
                if verbose {
                    eprintln!(
                        "Warning: {} DataTransfer upload was not detected, trying file chooser fallback: {}",
                        provider.display_name(),
                        e
                    );
                }
                return upload_attachments_via_file_chooser(
                    config_path,
                    provider,
                    image_paths,
                    file_paths,
                    verbose,
                );
            }
        }
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum SelectionKind {
    Model,
    Reasoning,
}

impl SelectionKind {
    fn display_name(self) -> &'static str {
        match self {
            SelectionKind::Model => "model",
            SelectionKind::Reasoning => "reasoning",
        }
    }
}

fn switch_semantic_option(
    config_path: &str,
    provider: Provider,
    target_aliases: &[&str],
    verification_aliases: &[&str],
    kind: SelectionKind,
    verbose: bool,
) -> Result<(), String> {
    if provider == Provider::Claude {
        return Err("Semantic option selection is not supported for Claude".to_string());
    }
    let primary_target = target_aliases
        .first()
        .ok_or_else(|| format!("No {} target was provided", kind.display_name()))?;
    if verification_aliases.is_empty() {
        return Err(format!(
            "No {} verification aliases were provided",
            kind.display_name()
        ));
    }

    let request = serde_json::json!({
        "provider": provider.to_string(),
        "kind": kind.display_name(),
        "targetAliases": target_aliases,
        "verificationAliases": verification_aliases,
    });
    let request_json = serde_json::to_string(&request)
        .map_err(|error| format!("Failed to serialize selection request: {error}"))?;
    let helper = include_str!("model-selection.cjs");
    let js = format!(
        r#"() => {{
            {helper}
            window.__ask_bridge_selection_status = 'pending';
            (async () => {{
                try {{
                    const result = await globalThis.AskBridgeModelSelection.selectProviderOption({request_json});
                    if (result.ok) {{
                        window.__ask_bridge_selection_status = 'success:' + result.selected;
                    }} else {{
                        const available = result.available && result.available.length
                            ? '; available options: ' + result.available.join(', ')
                            : '';
                        window.__ask_bridge_selection_status = 'error: ' + result.error + available;
                    }}
                }} catch (error) {{
                    window.__ask_bridge_selection_status = 'error: ' + error.message;
                }}
            }})();
            return true;
        }}"#
    );

    if verbose {
        println!(
            "Switching {} {} to '{}'...",
            provider.display_name(),
            kind.display_name(),
            primary_target
        );
    }

    let start_result = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )?;
    let start_parsed = parse_script_result(&start_result)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err(format!(
            "Failed to initiate {} switch script",
            kind.display_name()
        ));
    }

    let mut wait_cycles = 0;
    let mut status = String::from("pending");
    // ChatGPT may wait up to 5s for the picker and traverse six nested levels
    // twice when post-click verification must reopen the menu.
    while status == "pending" && wait_cycles < 180 {
        thread::sleep(Duration::from_millis(200));
        let check_result = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => window.__ask_bridge_selection_status || 'pending'"
            }),
        )?;
        status = parse_script_result(&check_result)?
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("Invalid {} switch status", kind.display_name()))?;
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return Err(format!("{} switch failed: {}", kind.display_name(), status));
    }
    if status == "pending" {
        return Err(format!(
            "Timed out waiting for {} switch",
            kind.display_name()
        ));
    }
    if !status.starts_with("success:") {
        return Err(format!(
            "Unexpected {} switch status: {status}",
            kind.display_name()
        ));
    }

    if verbose {
        println!("{} switched successfully ({status})", kind.display_name());
    }
    thread::sleep(Duration::from_millis(500));

    Ok(())
}

fn claude_model_switch_script(target_json: &str) -> String {
    let template = r#"() => {
        window.__switch_model_status = 'pending';
        (async () => {
            try {
                const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
                const norm = (s) => (s || '').toLowerCase().replace(/[\s.\-_]/g, '');
                const labelOf = (el) => ((el.innerText || el.textContent || '').split('\n')[0] || '').trim();
                const target = norm(__TARGET_MODEL__);
                if (!target) { window.__switch_model_status = 'error: empty target'; return; }
                document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
                await sleep(300);
                let trigger = document.querySelector('[data-testid="model-selector-dropdown"]');
                if (!trigger) {
                    trigger = Array.from(document.querySelectorAll('button')).find((button) => {
                        const popup = button.getAttribute('aria-haspopup');
                        if (popup !== 'menu' && popup !== 'listbox') return false;
                        const label = [button.getAttribute('aria-label'), button.textContent].filter(Boolean).join(' ');
                        return /model|claude|opus|sonnet|haiku|fable/i.test(label);
                    });
                }
                if (!trigger) { window.__switch_model_status = 'error: Claude model selector not found'; return; }
                trigger.click();
                await sleep(800);
                const visited = new Set();
                let clicked = false;
                let chosen = '';
                for (let depth = 0; depth < 4 && !clicked; depth++) {
                    const items = Array.from(document.querySelectorAll('[role="menuitem"], [role="option"], [role="menuitemradio"]'));
                    const leaves = items.filter((it) => it.getAttribute('aria-haspopup') !== 'menu');
                    let match = leaves.find((it) => norm(labelOf(it)) === target);
                    if (!match) match = leaves.find((it) => norm(labelOf(it)).startsWith(target));
                    if (match) {
                        match.click();
                        clicked = true;
                        chosen = labelOf(match);
                        break;
                    }
                    const trigs = items.filter((it) => it.getAttribute('aria-haspopup') === 'menu');
                    const trig = trigs.find((it) => !visited.has(norm(it.innerText)));
                    if (!trig) break;
                    visited.add(norm(trig.innerText));
                    trig.dispatchEvent(new MouseEvent('pointerenter', { bubbles: true }));
                    trig.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
                    trig.click();
                    await sleep(700);
                }
                document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 27, bubbles: true }));
                if (!clicked) {
                    window.__switch_model_status = 'error: model not found in menu';
                    return;
                }
                await sleep(400);
                window.__switch_model_status = 'success:' + chosen;
            } catch (e) {
                window.__switch_model_status = 'error: ' + e.message;
            }
        })();
        return true;
    }"#;
    template.replace("__TARGET_MODEL__", target_json)
}

/// Switch the selected provider to the specified model. ChatGPT and Gemini use
/// exact primary-label matching; Claude retains its existing selector path.
fn switch_model(
    config_path: &str,
    provider: Provider,
    model: &str,
    verbose: bool,
) -> Result<(), String> {
    if model.trim().is_empty() {
        return Err("Empty model name".to_string());
    }
    if provider == Provider::Grok {
        let aliases = grok_mode_aliases(model).ok_or_else(|| {
            format!(
                "Unsupported Grok mode '{model}'. Supported values: auto, fast, expert, build, heavy"
            )
        })?;
        return switch_semantic_option(
            config_path,
            provider,
            aliases,
            aliases,
            SelectionKind::Model,
            verbose,
        );
    }
    if provider != Provider::Claude {
        return switch_semantic_option(
            config_path,
            provider,
            &[model.trim()],
            &[model.trim()],
            SelectionKind::Model,
            verbose,
        );
    }
    let target_json = serde_json::to_string(model.trim())
        .map_err(|e| format!("Failed to serialize model name: {}", e))?;

    if verbose {
        println!(
            "Switching {} model to '{}'...",
            provider.display_name(),
            model.trim()
        );
    }

    let js = claude_model_switch_script(&target_json);

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )?;
    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate model switch script".to_string());
    }

    let mut wait_cycles = 0;
    let mut status = String::from("pending");
    while status == "pending" && wait_cycles < 60 {
        thread::sleep(Duration::from_millis(200));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": "() => window.__switch_model_status || 'pending'" }),
        )?;
        if let Some(s) = parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_str().map(|r| r.to_string()))
        {
            status = s;
        }
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return Err(format!("Model switch failed: {}", status));
    }
    if status == "pending" {
        return Err("Timed out waiting for model switch".to_string());
    }

    if verbose {
        println!("Model switched successfully ({})", status);
    }

    // Give the UI a moment to settle after switching models
    thread::sleep(Duration::from_millis(500));

    Ok(())
}

fn switch_reasoning(
    config_path: &str,
    provider: Provider,
    reasoning: ReasoningRequest,
    verbose: bool,
) -> Result<(), String> {
    switch_semantic_option(
        config_path,
        provider,
        reasoning.target_aliases(),
        reasoning.verification_aliases(),
        SelectionKind::Reasoning,
        verbose,
    )
}

/// ChatGPT splits its composer into "Chat" and "Work" modes. ask-bridge targets
/// Chat, so switch back when the home composer is left in Work mode.
fn chatgpt_chat_mode_script() -> &'static str {
    r#"async () => {
        const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
        const isChatMode = () => document.querySelector('form[data-chatgpt-composer]') !== null;
        const findModeGroup = () => Array.from(document.querySelectorAll('[role="group"]'))
            .find((group) => group.querySelectorAll(':scope > button[aria-pressed]').length === 2);

        if (isChatMode()) return { status: 'chat' };

        const group = findModeGroup();
        if (!group) return { status: 'unavailable' };

        const buttons = Array.from(group.querySelectorAll(':scope > button[aria-pressed]'));
        const chatButton = buttons.find((button) =>
            /^(chat|對話|对话|チャット|채팅)$/i.test((button.innerText || button.textContent || '').trim())
        ) || buttons[0];
        chatButton.click();

        for (let attempt = 0; attempt < 40; attempt += 1) {
            await sleep(125);
            if (isChatMode()) return { status: 'switched' };
        }
        return { status: 'failed', pressed: chatButton.getAttribute('aria-pressed') };
    }"#
}

fn temporary_chat_script(provider: Provider, action: &str) -> String {
    let helper = include_str!("temporary-chat.cjs");
    format!(
        "() => {{\n{helper}\nreturn globalThis.AskBridgeTemporaryChat.{action}(\"{provider}\", document);\n}}"
    )
}

/// Fail-closed temporary mode gate for `--temporary`: activate the
/// provider's temporary mode and only return Ok once the page positively
/// confirms it. If the mode cannot be confirmed (control missing, account
/// not eligible, provider UI changed), the caller aborts and the prompt is
/// never sent, so it cannot silently land in the normal chat history.
fn ensure_temporary_chat(
    config_path: &str,
    provider: Provider,
    verbose: bool,
) -> Result<(), String> {
    let activate = temporary_chat_script(provider, "activateTemporaryChat");
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": activate }),
    )?;
    let state = parse_script_result(&res)?;
    if state
        .get("active")
        .and_then(|active| active.as_bool())
        .unwrap_or(false)
    {
        if verbose {
            println!(
                "Confirmed {} mode for {}.",
                provider.temporary_mode_name(),
                provider.display_name()
            );
        }
        return Ok(());
    }

    // The control may render after the composer; keep polling for a positive
    // confirmation and retry activation periodically.
    let inspect = temporary_chat_script(provider, "inspectTemporaryChat");
    let mut last_state = state;
    for attempt in 0..80 {
        thread::sleep(Duration::from_millis(125));
        let script = if attempt > 0 && attempt % 20 == 0 {
            &activate
        } else {
            &inspect
        };
        let res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": script }),
        )?;
        last_state = parse_script_result(&res)?;
        if last_state
            .get("active")
            .and_then(|active| active.as_bool())
            .unwrap_or(false)
        {
            if verbose {
                println!(
                    "Confirmed {} mode for {}.",
                    provider.temporary_mode_name(),
                    provider.display_name()
                );
            }
            return Ok(());
        }
    }

    Err(format!(
        "Could not confirm {} is in {} mode (last state: {}). Refusing to send the prompt, because it would be saved to the normal chat history. The provider UI may have changed, or this account may not offer temporary chats.",
        provider.display_name(),
        provider.temporary_mode_name(),
        last_state
    ))
}

fn ensure_chatgpt_chat_mode(config_path: &str, verbose: bool) -> Result<(), String> {
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": chatgpt_chat_mode_script() }),
    )?;
    let parsed = parse_script_result(&res)?;
    match parsed.get("status").and_then(|status| status.as_str()) {
        Some("chat") => Ok(()),
        Some("switched") => {
            if verbose {
                println!("Switched ChatGPT composer from Work to Chat mode.");
            }
            Ok(())
        }
        Some("unavailable") => {
            if verbose {
                println!(
                    "ChatGPT Chat/Work mode toggle not found; continuing with the current composer."
                );
            }
            Ok(())
        }
        _ => Err(format!(
            "Failed to switch ChatGPT composer to Chat mode: {}",
            parsed
        )),
    }
}

fn wait_for_submit_status(config_path: &str) -> Result<String, String> {
    let mut wait_cycles = 0;
    let mut status = String::from("pending");

    // Page-side submission scripts may wait up to 15s for ChatGPT/Gemini to
    // enable the send button, so keep this host-side polling window longer.
    while status == "pending" && wait_cycles < 180 {
        thread::sleep(Duration::from_millis(100));
        let check_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": "() => window.__submit_status || 'pending'"
            }),
        )?;
        if let Some(s) = parse_script_result(&check_res)
            .ok()
            .and_then(|p| p.as_str().map(|str_ref| str_ref.to_string()))
        {
            status = s;
        }
        wait_cycles += 1;
    }

    if status.starts_with("error:") {
        return Err(status);
    }

    if status == "pending" {
        return Err("Timed out waiting for send button to activate and submit".to_string());
    }

    Ok(status)
}

fn visible_composer_lookup_js() -> &'static str {
    r#"const findVisibleComposer = (selectors) => selectors
        .flatMap((selector) => Array.from(document.querySelectorAll(selector)))
        .find((el) => isVisible(el) && !el.disabled && el.getAttribute('aria-disabled') !== 'true');"#
}

fn focus_and_clear_composer(config_path: &str, provider: Provider) -> Result<(), String> {
    let js = r#"() => {
            const composerSelectors = __COMPOSER_SELECTORS__;
            const isVisible = (el) => {
                if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                const style = window.getComputedStyle(el);
                if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                const rect = el.getBoundingClientRect();
                return rect.width > 0 && rect.height > 0;
            };
            __VISIBLE_COMPOSER_LOOKUP__
            const el = findVisibleComposer(composerSelectors);
            if (!el) {
                return { ok: false, error: 'composer not found' };
            }

            el.focus();
            try {
                const range = document.createRange();
                range.selectNodeContents(el);
                const sel = window.getSelection();
                sel.removeAllRanges();
                sel.addRange(range);
                document.execCommand('delete');
            } catch (e) {}

            const currentText = typeof el.value !== 'undefined' ? el.value : (el.innerText || el.textContent || '');
            if ((currentText || '').trim().length > 0) {
                if (typeof el.value !== 'undefined') {
                    el.value = '';
                    if (el._valueTracker) {
                        el._valueTracker.setValue('');
                    }
                } else {
                    el.innerHTML = '<p><br></p>';
                }
                el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'deleteContentBackward' }));
                el.dispatchEvent(new Event('change', { bubbles: true }));
            }

            el.focus();
            return { ok: true };
        }"#
    .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json())
    .replace("__VISIBLE_COMPOSER_LOOKUP__", visible_composer_lookup_js());

    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({ "function": js }),
    )?;
    let parsed = parse_script_result(&res)?;
    if parsed
        .get("ok")
        .and_then(|ok| ok.as_bool())
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err(parsed
            .get("error")
            .and_then(|err| err.as_str())
            .unwrap_or("failed to focus and clear composer")
            .to_string())
    }
}

fn wait_for_chatgpt_agent_menu(config_path: &str) -> Result<(), String> {
    let js = r#"() => {
            const isVisible = (el) => {
                if (!el) return false;
                const style = window.getComputedStyle(el);
                if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                const rect = el.getBoundingClientRect();
                return rect.width > 0 && rect.height > 0;
            };
            const composerSelectors = __COMPOSER_SELECTORS__;
            const composer = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);
            const composerRect = composer ? composer.getBoundingClientRect() : null;
            const isNearComposer = (el) => {
                if (!composerRect) return true;
                const rect = el.getBoundingClientRect();
                const itemCenterX = (rect.left + rect.right) / 2;
                const composerCenterX = (composerRect.left + composerRect.right) / 2;
                const maxHorizontalDistance = Math.max(500, composerRect.width);
                return Math.abs(itemCenterX - composerCenterX) <= maxHorizontalDistance &&
                    Math.abs(rect.top - composerRect.bottom) <= 500;
            };
            const items = Array.from(document.querySelectorAll(
                '.popover .__menu-item, [class*="popover"] .__menu-item, [role="menuitem"], [role="option"], [cmdk-item]'
            ))
                .filter((el) => isVisible(el) && isNearComposer(el))
                .map((el) => (el.innerText || el.textContent || '').trim())
                .filter(Boolean);

            return { ok: items.length > 0, items: items.slice(0, 5) };
        }"#
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::ChatGpt.composer_selectors_json(),
    );

    let mut last_state = String::new();
    for _ in 0..40 {
        thread::sleep(Duration::from_millis(125));
        let res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": js }),
        )?;
        let parsed = parse_script_result(&res)?;
        if parsed
            .get("ok")
            .and_then(|ok| ok.as_bool())
            .unwrap_or(false)
        {
            return Ok(());
        }
        last_state = parsed.to_string();
    }

    Err(format!(
        "Timed out waiting for ChatGPT agent menu after typing mention ({})",
        last_state
    ))
}

fn wait_for_chatgpt_agent_selection(config_path: &str) -> Result<(), String> {
    let js = r#"() => {
            const composerSelectors = __COMPOSER_SELECTORS__;
            const composer = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);
            if (!composer) {
                return { ok: false, error: 'composer not found' };
            }
            const agentPill = composer.querySelector(
                '[data-id="agent"], [data-system-hint-type="agent"], [data-symbol="ecosystemMention"], [data-inline-selection-pill][contenteditable="false"]'
            );
            return {
                ok: Boolean(agentPill),
                text: (composer.innerText || composer.textContent || '').trim(),
                keyword: agentPill ? (agentPill.getAttribute('data-keyword') || agentPill.textContent || '').trim() : ''
            };
        }"#
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::ChatGpt.composer_selectors_json(),
    );

    let mut last_state = String::new();
    for _ in 0..40 {
        thread::sleep(Duration::from_millis(125));
        let res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({ "function": js }),
        )?;
        let parsed = parse_script_result(&res)?;
        if parsed
            .get("ok")
            .and_then(|ok| ok.as_bool())
            .unwrap_or(false)
        {
            return Ok(());
        }
        last_state = parsed.to_string();
    }

    Err(format!(
        "Timed out waiting for ChatGPT agent selection after Tab ({})",
        last_state
    ))
}

fn submit_regular_prompt(
    config_path: &str,
    provider: Provider,
    prompt: &str,
) -> Result<String, String> {
    let prompt_json = serde_json::to_string(prompt)
        .map_err(|e| format!("Failed to serialize prompt text: {}", e))?;
    let set_and_submit_js = r#"() => {
            window.__submit_status = 'pending';
            (async () => {
                try {
                    const composerSelectors = __COMPOSER_SELECTORS__;
                    const sendSelectors = __SEND_SELECTORS__;
                    const stopSelectors = __STOP_SELECTORS__;
                    const isVisible = (el) => {
                        if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                        const style = window.getComputedStyle(el);
                        if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                        const rect = el.getBoundingClientRect();
                        return rect.width > 0 && rect.height > 0;
                    };
                    const isStopButton = (el) => stopSelectors.some((s) => {
                        try { return el.matches(s); } catch (e) { return false; }
                    });

                    __VISIBLE_COMPOSER_LOOKUP__
                    const el = findVisibleComposer(composerSelectors);
                    if (!el) {
                        window.__submit_status = 'error: composer not found';
                        return;
                    }
                    el.focus();
                    
                    const value = __PROMPT__;
                    el.focus();
                    
                    try {
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                    } catch (e) {}
                    
                    let pasted = false;
                    try {
                        const dataTransfer = new DataTransfer();
                        dataTransfer.setData('text/plain', value);
                        const event = new ClipboardEvent('paste', {
                            bubbles: true,
                            cancelable: true
                        });
                        Object.defineProperty(event, 'clipboardData', {
                            value: dataTransfer,
                            writable: false,
                            configurable: true
                        });
                        el.dispatchEvent(event);
                        // 等待 React 非同步處理 paste 事件，避免同步讀取仍為空而誤判
                        // paste 失敗，導致 insertText fallback 重複插入文字（pingping）。
                        await new Promise(r => setTimeout(r, 50));
                        
                        const currentText = typeof el.value !== 'undefined' ? el.value : el.textContent;
                        if (currentText && currentText.trim().length > 0) {
                            pasted = true;
                        }
                    } catch (e) {}
                    
                    if (!pasted) {
                        const success = document.execCommand('insertText', false, value);
                        if (!success) {
                            if (typeof el.value !== 'undefined') {
                                el.value = value;
                                if (el._valueTracker) {
                                    el._valueTracker.setValue('');
                                }
                            } else {
                                el.innerText = value;
                            }
                            el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: value }));
                            el.dispatchEvent(new Event('change', { bubbles: true }));
                        }
                    }
                    
                    const findAndClickSendButton = () => {
                        for (const s of sendSelectors) {
                            const btn = document.querySelector(s);
                            // ChatGPT 的送出/停止按鈕共用 #composer-submit-button，
                            // 必須排除停止型態，否則會誤點成「停止回應」。
                            if (isVisible(btn) && !isStopButton(btn)) {
                                btn.click();
                                return { ok: true, clicked: true, buttonLabel: btn.getAttribute('aria-label') };
                            }
                        }
                        return null;
                    };
                    
                    let result = findAndClickSendButton();
                    if (result) {
                        window.__submit_status = 'success:' + JSON.stringify(result);
                        return;
                    }

                    for (let i = 0; i < 150; i++) {
                        await new Promise(r => setTimeout(r, 100));
                        result = findAndClickSendButton();
                        if (result) {
                            window.__submit_status = 'success:' + JSON.stringify(result);
                            return;
                        }
                    }
                    
                    window.__submit_status = 'error: Send button did not become active/enabled';
                } catch (e) {
                    window.__submit_status = 'error: ' + e.message;
                }
            })();
            return true;
        }"#
    .replace("__COMPOSER_SELECTORS__", provider.composer_selectors_json())
    .replace("__SEND_SELECTORS__", provider.send_button_selectors_json())
    .replace("__STOP_SELECTORS__", provider.stop_button_selectors_json())
    .replace("__VISIBLE_COMPOSER_LOOKUP__", visible_composer_lookup_js())
    .replace("__PROMPT__", &prompt_json);

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": set_and_submit_js
        }),
    )?;

    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate text entry and submission script".to_string());
    }

    wait_for_submit_status(config_path)
}

fn submit_chatgpt_agent_prompt(
    config_path: &str,
    parts: &ChatGptAgentPrompt<'_>,
    verbose: bool,
) -> Result<String, String> {
    if verbose {
        println!(
            "Selecting ChatGPT agent '{}' before submitting prompt...",
            parts.agent_mention
        );
    }

    focus_and_clear_composer(config_path, Provider::ChatGpt)?;
    call_mcp_tool(
        config_path,
        "type_text",
        serde_json::json!({
            "text": parts.agent_mention
        }),
    )?;
    wait_for_chatgpt_agent_menu(config_path)?;
    call_mcp_tool(
        config_path,
        "press_key",
        serde_json::json!({
            "key": "Tab",
            "includeSnapshot": false
        }),
    )?;
    wait_for_chatgpt_agent_selection(config_path)?;

    let body_json = serde_json::to_string(parts.body)
        .map_err(|e| format!("Failed to serialize prompt body: {}", e))?;
    let paste_and_submit_js = r#"() => {
            window.__submit_status = 'pending';
            (async () => {
                try {
                    const sendSelectors = __SEND_SELECTORS__;
                    const stopSelectors = __STOP_SELECTORS__;
                    const composerSelectors = __COMPOSER_SELECTORS__;
                    const el = composerSelectors.map((s) => document.querySelector(s)).find(Boolean);
                    if (!el) {
                        window.__submit_status = 'error: composer not found';
                        return;
                    }
                    const agentPill = el.querySelector(
                        '[data-id="agent"], [data-system-hint-type="agent"], [data-symbol="ecosystemMention"], [data-inline-selection-pill][contenteditable="false"]'
                    );
                    if (!agentPill) {
                        window.__submit_status = 'error: ChatGPT agent was not selected into the composer';
                        return;
                    }

                    const body = __BODY__;
                    const currentText = el.textContent || '';
                    const value = currentText && !/\s$/.test(currentText) ? ' ' + body : body;
                    el.focus();

                    try {
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        range.collapse(false);
                        const sel = window.getSelection();
                        sel.removeAllRanges();
                        sel.addRange(range);
                    } catch (e) {}

                    let pasted = false;
                    try {
                        const dataTransfer = new DataTransfer();
                        dataTransfer.setData('text/plain', value);
                        const event = new ClipboardEvent('paste', {
                            bubbles: true,
                            cancelable: true
                        });
                        Object.defineProperty(event, 'clipboardData', {
                            value: dataTransfer,
                            writable: false,
                            configurable: true
                        });
                        el.dispatchEvent(event);
                        // 等待 React 非同步處理 paste 事件，避免同步讀取誤判 paste 失敗
                        // 而走 insertText fallback，造成文字重複插入。
                        await new Promise(r => setTimeout(r, 50));
                        const afterPasteText = el.innerText || el.textContent || '';
                        pasted = afterPasteText.includes(body);
                    } catch (e) {}

                    if (!pasted) {
                        const success = document.execCommand('insertText', false, value);
                        if (!success) {
                            el.appendChild(document.createTextNode(value));
                            el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: value }));
                            el.dispatchEvent(new Event('change', { bubbles: true }));
                        }
                    }

                    const afterText = el.innerText || el.textContent || '';
                    if (!afterText.includes(body)) {
                        window.__submit_status = 'error: prompt body was not pasted after ChatGPT agent selection';
                        return;
                    }

                    const isVisible = (el) => {
                        if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                        const style = window.getComputedStyle(el);
                        if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                        const rect = el.getBoundingClientRect();
                        return rect.width > 0 && rect.height > 0;
                    };
                    const isStopButton = (el) => stopSelectors.some((s) => {
                        try { return el.matches(s); } catch (e) { return false; }
                    });

                    const findAndClickSendButton = () => {
                        for (const s of sendSelectors) {
                            const btn = document.querySelector(s);
                            // ChatGPT 的送出/停止按鈕共用 #composer-submit-button，
                            // 必須排除停止型態，否則會誤點成「停止回應」。
                            if (isVisible(btn) && !isStopButton(btn)) {
                                btn.click();
                                return { ok: true, clicked: true, buttonLabel: btn.getAttribute('aria-label') };
                            }
                        }
                        return null;
                    };

                    let result = findAndClickSendButton();
                    if (result) {
                        window.__submit_status = 'success:' + JSON.stringify(result);
                        return;
                    }

                    for (let i = 0; i < 150; i++) {
                        await new Promise(r => setTimeout(r, 100));
                        result = findAndClickSendButton();
                        if (result) {
                            window.__submit_status = 'success:' + JSON.stringify(result);
                            return;
                        }
                    }

                    window.__submit_status = 'error: Send button did not become active/enabled';
                } catch (e) {
                    window.__submit_status = 'error: ' + e.message;
                }
            })();
            return true;
        }"#
    .replace(
        "__COMPOSER_SELECTORS__",
        Provider::ChatGpt.composer_selectors_json(),
    )
    .replace(
        "__SEND_SELECTORS__",
        Provider::ChatGpt.send_button_selectors_json(),
    )
    .replace(
        "__STOP_SELECTORS__",
        Provider::ChatGpt.stop_button_selectors_json(),
    )
    .replace("__BODY__", &body_json);

    let start_res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": paste_and_submit_js
        }),
    )?;
    let start_parsed = parse_script_result(&start_res)?;
    if !start_parsed.as_bool().unwrap_or(false) {
        return Err("Failed to initiate ChatGPT agent prompt submission script".to_string());
    }

    wait_for_submit_status(config_path)
}

fn submit_prompt_to_provider(
    config_path: &str,
    provider: Provider,
    prompt: &str,
    verbose: bool,
) -> Result<String, String> {
    if provider == Provider::ChatGpt
        && let Some(parts) = parse_chatgpt_agent_prompt(prompt)
    {
        return submit_chatgpt_agent_prompt(config_path, &parts, verbose);
    }

    submit_regular_prompt(config_path, provider, prompt)
}

fn ensure_provider_tab(
    config_path: &str,
    provider: Provider,
    force_new: bool,
    headless: bool,
    verbose: bool,
) -> Result<(), String> {
    ensure_provider_tab_with_url(
        config_path,
        provider,
        force_new,
        headless,
        verbose,
        provider.home_url(),
    )
}

fn ensure_provider_tab_with_url(
    config_path: &str,
    provider: Provider,
    force_new: bool,
    headless: bool,
    verbose: bool,
    initial_url: &str,
) -> Result<(), String> {
    if verbose {
        println!("Checking open Chrome tabs...");
    }
    let list_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;

    let text = list_res
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|obj| obj.get("text"))
        .and_then(|t| t.as_str())
        .ok_or_else(|| format!("Invalid list_pages response structure: {:?}", list_res))?;

    let pages = parse_pages(text);

    let mut new_session_page_id = None;

    if force_new {
        if verbose {
            println!("Opening a brand new {} session...", provider.display_name());
        }
        call_mcp_tool(
            config_path,
            "new_page",
            serde_json::json!({
                "url": initial_url
            }),
        )?;

        let refreshed_pages_res = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
        let refreshed_text = refreshed_pages_res
            .get("content")
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|obj| obj.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                format!(
                    "Invalid refreshed list_pages response structure: {:?}",
                    refreshed_pages_res
                )
            })?;
        let refreshed_pages = parse_pages(refreshed_text);
        let new_page_id = unique_new_page_id(&pages, &refreshed_pages)?;

        if verbose {
            println!(
                "Selecting new {} tab (ID: {}) while preserving existing tabs...",
                provider.display_name(),
                new_page_id
            );
        }
        call_mcp_tool(
            config_path,
            "select_page",
            serde_json::json!({
                "pageId": new_page_id,
                "bringToFront": !headless
            }),
        )?;
        new_session_page_id = Some(new_page_id);
    } else {
        let provider_pages: Vec<&Page> = pages
            .iter()
            .filter(|page| provider.owns_url(&page.url))
            .collect();

        let provider_page_id = if provider_pages.len() > 1 {
            let mut page_states = Vec::with_capacity(provider_pages.len());
            for page in &provider_pages {
                call_mcp_tool(
                    config_path,
                    "select_page",
                    serde_json::json!({
                        "pageId": page.id,
                        "bringToFront": false
                    }),
                )?;
                let login_state = check_login_status(config_path, provider, verbose)
                    .unwrap_or(LoginState::Unknown);
                page_states.push(PageLoginState {
                    id: page.id,
                    selected: page.selected,
                    login_state,
                });
            }
            preferred_provider_page_id(&page_states)
        } else {
            provider_pages.first().map(|page| page.id)
        };

        match provider_page_id {
            Some(page_id) => {
                let page = provider_pages
                    .iter()
                    .find(|page| page.id == page_id)
                    .ok_or_else(|| "Selected provider page disappeared".to_string())?;
                if verbose {
                    println!(
                        "Found {} tab (ID: {}, selected: {}). Selecting/focusing...",
                        provider.display_name(),
                        page.id,
                        page.selected
                    );
                }
                call_mcp_tool(
                    config_path,
                    "select_page",
                    serde_json::json!({
                        "pageId": page.id,
                        "bringToFront": !headless
                    }),
                )?;
            }
            None => {
                // No provider tab. If there is only one blank tab, navigate it. Otherwise open a new page.
                if pages.len() == 1
                    && (pages[0].url == "about:blank"
                        || pages[0].url.contains("new-tab-page")
                        || pages[0].url.contains("chrome://welcome"))
                {
                    if verbose {
                        println!(
                            "Navigating existing blank tab to {}...",
                            provider.display_name()
                        );
                    }
                    call_mcp_tool(
                        config_path,
                        "navigate_page",
                        serde_json::json!({
                            "url": initial_url
                        }),
                    )?;
                } else {
                    if verbose {
                        println!("Opening a new tab for {}...", provider.display_name());
                    }
                    call_mcp_tool(
                        config_path,
                        "new_page",
                        serde_json::json!({
                            "url": initial_url
                        }),
                    )?;
                }
            }
        }
    }

    // Wait for the provider composer to be present.
    if verbose {
        println!("Waiting for {} to load...", provider.display_name());
    }
    for attempt in 0..90 {
        if attempt > 0 && attempt % 10 == 0 {
            if let Some(page_id) = new_session_page_id {
                let current_pages_res =
                    call_mcp_tool(config_path, "list_pages", serde_json::json!({}))?;
                let current_pages_text = current_pages_res
                    .get("content")
                    .and_then(|content| content.as_array())
                    .and_then(|items| items.first())
                    .and_then(|item| item.get("text"))
                    .and_then(|text| text.as_str())
                    .ok_or_else(|| {
                        format!(
                            "Invalid list_pages response while verifying new tab: {:?}",
                            current_pages_res
                        )
                    })?;
                let page = parse_pages(current_pages_text)
                    .into_iter()
                    .find(|page| page.id == page_id)
                    .ok_or_else(|| {
                        format!(
                            "New {} tab (ID: {}) disappeared; refusing to reuse an existing tab",
                            provider.display_name(),
                            page_id
                        )
                    })?;

                call_mcp_tool(
                    config_path,
                    "select_page",
                    serde_json::json!({
                        "pageId": page.id,
                        "bringToFront": !headless
                    }),
                )?;
                continue;
            }

            let page_opt = call_mcp_tool(config_path, "list_pages", serde_json::json!({}))
                .ok()
                .and_then(|response| {
                    response
                        .get("content")
                        .and_then(|c| c.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|obj| obj.get("text"))
                        .and_then(|t| t.as_str())
                        .map(|t| t.to_string())
                })
                .and_then(|text| {
                    parse_pages(&text)
                        .into_iter()
                        .find(|page| provider.owns_url(&page.url))
                });
            if let Some(page) = page_opt {
                let _ = call_mcp_tool(
                    config_path,
                    "select_page",
                    serde_json::json!({
                        "pageId": page.id,
                        "bringToFront": !headless
                    }),
                );
            }
        }

        let ready_res = call_mcp_tool(
            config_path,
            "evaluate_script",
            serde_json::json!({
                "function": provider.ready_check_js()
            }),
        );
        let ready_res = match ready_res {
            Ok(res) => res,
            Err(e) => {
                if verbose {
                    eprintln!(
                        "Warning: Failed to check {} readiness: {}",
                        provider.display_name(),
                        e
                    );
                }
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        if let Ok(parsed) = parse_script_result(&ready_res) {
            let is_ready = parsed.as_bool().unwrap_or(false);
            if is_ready {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(500));
    }

    Err(format!(
        "Timeout waiting for {} page to load",
        provider.display_name()
    ))
}

fn check_login_status(
    config_path: &str,
    provider: Provider,
    verbose: bool,
) -> Result<LoginState, String> {
    let res = call_mcp_tool(
        config_path,
        "evaluate_script",
        serde_json::json!({
            "function": provider.login_signals_js()
        }),
    )?;

    let parsed = parse_script_result(&res)?;
    let signals: LoginSignals = serde_json::from_value(parsed)
        .map_err(|e| format!("Failed to parse login signals: {}", e))?;
    if verbose {
        println!(
            "{} login signals: account={}, auth_control={}, auth_path={}, composer={}, stable={}",
            provider.display_name(),
            signals.account,
            signals.auth_control,
            signals.auth_path,
            signals.composer,
            signals.stable
        );
    }
    Ok(signals.state(provider))
}

fn wait_for_login_completion(
    config_path: &str,
    provider: Provider,
    timeout_seconds: u64,
    verbose: bool,
) -> (LoginState, bool) {
    let timeout = Duration::from_secs(timeout_seconds.max(1));
    let start = Instant::now();
    let display_name = provider.display_name();

    if verbose {
        println!(
            "Waiting for {} login status every second (timeout: {} seconds)...",
            display_name,
            timeout_seconds.max(1)
        );
    } else {
        println!("Waiting for login completion (checking every second)...");
    }

    loop {
        let state = match check_login_status(config_path, provider, verbose) {
            Ok(state) => state,
            Err(e) => {
                if verbose {
                    println!(
                        "Warning: Failed to check {} login status: {}",
                        display_name, e
                    );
                }
                LoginState::Unknown
            }
        };

        if state == LoginState::LoggedIn {
            return (LoginState::LoggedIn, false);
        }

        if start.elapsed() >= timeout {
            return (state, true);
        }

        thread::sleep(Duration::from_secs(1));
    }
}

fn print_chrome_diagnostics(profile_path: &str) {
    let snapshot = inspect_chrome_debug_port(profile_path);
    let recorded_pid = read_chrome_pid().unwrap_or_else(|| "unknown".to_string());

    println!("Chrome diagnostics:");
    println!("  profile: {}", profile_path);
    println!("  recorded PID: {}", recorded_pid);
    println!("  listener PIDs: {:?}", snapshot.listener_pids);
    println!("  ask-bridge owner PIDs: {:?}", snapshot.ask_pids);
    println!(
        "  CDP browser identity recorded: {}",
        snapshot
            .record
            .and_then(|record| record.browser_id)
            .is_some()
    );
}

/// How long to wait for a non-tty stdin to produce its first byte (or EOF)
/// when a prompt argument was already provided. Agent harnesses (Claude Code,
/// Codex) run commands with a pipe they may never close; blocking on EOF hung
/// whole runs (2026-07-11).
const STDIN_PIPE_GRACE: Duration = Duration::from_secs(2);

enum StdinProbe {
    Data,
    Eof,
}

/// Read stdin on a helper thread, signalling the first byte (or EOF) on one
/// channel and the full content on another, so the caller can bound how long
/// it waits for a pipe that might never deliver anything.
fn spawn_stdin_reader() -> (
    std::sync::mpsc::Receiver<StdinProbe>,
    std::sync::mpsc::Receiver<std::io::Result<String>>,
) {
    let (probe_tx, probe_rx) = std::sync::mpsc::channel();
    let (data_tx, data_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut first = [0u8; 1];
        match stdin.read(&mut first) {
            Ok(0) => {
                let _ = probe_tx.send(StdinProbe::Eof);
                let _ = data_tx.send(Ok(String::new()));
            }
            Ok(_) => {
                let _ = probe_tx.send(StdinProbe::Data);
                let mut bytes = vec![first[0]];
                let result = stdin.read_to_end(&mut bytes).and_then(|_| {
                    String::from_utf8(bytes)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
                });
                let _ = data_tx.send(result);
            }
            Err(e) => {
                let _ = probe_tx.send(StdinProbe::Eof);
                let _ = data_tx.send(Err(e));
            }
        }
    });
    (probe_rx, data_rx)
}

/// With a prompt argument in hand piped stdin is an optional supplement: wait
/// up to `grace` for the pipe's first byte, then read a live pipe to EOF as
/// before; a silent pipe (agent harness holding it open) is treated as "no
/// piped input". Without a prompt argument stdin IS the prompt, so wait
/// unbounded exactly like upstream.
fn recv_piped_stdin(
    probe_rx: &std::sync::mpsc::Receiver<StdinProbe>,
    data_rx: &std::sync::mpsc::Receiver<std::io::Result<String>>,
    grace: Duration,
    has_prompt_argument: bool,
) -> std::io::Result<String> {
    if !has_prompt_argument {
        // stdin IS the prompt: wait unbounded like upstream, but after the
        // grace window tell the user what we are blocked on (an agent harness
        // holding the pipe open would otherwise hang here with no diagnostic).
        return match data_rx.recv_timeout(grace) {
            Ok(result) => result,
            Err(_) => {
                eprintln!(
                    "Waiting for a prompt on stdin (pipe is open; close it or pass a prompt argument)..."
                );
                data_rx.recv().unwrap_or(Ok(String::new()))
            }
        };
    }
    match probe_rx.recv_timeout(grace) {
        Ok(_) => data_rx.recv().unwrap_or(Ok(String::new())),
        Err(_) => {
            eprintln!(
                "No piped stdin data within {}s; continuing with the prompt argument only.",
                grace.as_secs()
            );
            Ok(String::new())
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cli = Cli::parse();
    if cli.command.is_none() {
        let is_stdin_terminal = io::stdin().is_terminal();
        if is_stdin_terminal && cli.prompt.as_deref() == Some("update") {
            cli.command = Some(Commands::Update);
        }
    }

    let command_verbose = match &cli.command {
        Some(Commands::Get { verbose, .. }) => cli.verbose || *verbose,
        _ => cli.verbose,
    };

    FORWARD_MCP_STDERR.store(command_verbose, std::sync::atomic::Ordering::Relaxed);

    if matches!(cli.command, Some(Commands::Config)) {
        if let Err(e) = run_config_command(
            cli.provider,
            cli.browser_path.clone(),
            cli.browser_profile_dir.clone(),
        ) {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }

        return Ok(());
    }
    if matches!(cli.command, Some(Commands::Update)) {
        if let Err(e) = run_update_command() {
            eprintln!("Update failed: {}", e);
            std::process::exit(1);
        }
        return Ok(());
    }

    let mut provider = match resolve_provider(cli.provider) {
        Ok(provider) => provider,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    let session_target = match cli.session.as_deref() {
        Some(session) => match resolve_session_target(provider, cli.provider.is_some(), session) {
            Ok(target) => {
                provider = target.0;
                Some(target)
            }
            Err(e) => {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        },
        None => None,
    };

    let feature_provider = match cli.command.as_ref() {
        Some(Commands::Open { url: Some(url) }) | Some(Commands::Get { url: Some(url), .. }) => {
            Provider::from_url(url).unwrap_or(provider)
        }
        _ => provider,
    };
    if let Err(e) = validate_provider_feature_support(feature_provider, &cli) {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }

    let selection_plan =
        match resolve_selection_plan(provider, cli.model.as_deref(), cli.reasoning.as_deref()) {
            Ok(plan) => plan,
            Err(e) => {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        };
    if selection_plan.used_legacy_model {
        eprintln!(
            "Warning: reasoning-like --model values are deprecated; use --reasoning instead."
        );
    }

    if !command_verbose {
        // SAFETY: Called before spawning other threads and before loading MCP config.
        unsafe {
            std::env::remove_var("MCP_DEBUG");
        }
    }
    if std::env::var("MCP_TIMEOUT").is_err() {
        // SAFETY: Called before spawning other threads and before loading MCP config.
        unsafe {
            std::env::set_var("MCP_TIMEOUT", "20");
        }
    }

    let is_terminal = io::stdout().is_terminal();
    let use_glow = is_terminal && is_glow_available();

    let is_headless = match &cli.command {
        Some(Commands::Login) => false, // Force headful only for login command so user can see it to log in
        Some(Commands::Get { .. }) => false, // Default get to headful for debugging by default
        _ => cli.headless, // Respect --headless (defaults to true) for all other commands (including Open)
    };

    let browser_settings = match resolve_browser_settings(
        cli.browser_path.as_deref(),
        cli.browser_profile_dir.as_deref(),
    ) {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    if matches!(cli.command, Some(Commands::Close)) {
        // Identity matching against the recorded Windows command line needs the
        // same representation used at launch (UNC under WSL), so prefer the
        // launch argument and fall back to the native profile path.
        let profile_path = match effective_chrome_profile_path(&browser_settings) {
            Ok(path) => path,
            Err(_) => match chrome_profile_path() {
                Ok(path) => path,
                Err(e) => {
                    eprintln!("Error locating Chrome profile: {}", e);
                    std::process::exit(1);
                }
            },
        };

        match close_ask_chrome_on_debug_port(&profile_path) {
            Ok(true) => println!("Closed ask-bridge Chrome browser instance."),
            Ok(false) => println!("No ask-bridge Chrome browser instance is running."),
            Err(e) => {
                eprintln!("Error closing ask-bridge Chrome browser instance: {}", e);
                std::process::exit(1);
            }
        }

        return Ok(());
    }

    if let Err(e) = check_node_runtime() {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }

    let config_path = match write_mcp_config(!command_verbose, is_headless) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    let restart_background = matches!(cli.command, Some(Commands::Login));
    if let Err(e) = start_chrome_if_needed(
        &browser_settings,
        is_headless,
        restart_background,
        command_verbose,
    ) {
        eprintln!("Error starting Chrome: {}", e);
        std::process::exit(1);
    }

    if let Some(command) = cli.command {
        match command {
            Commands::Open { url } => {
                if let Some(url) = url {
                    let page_provider = Provider::from_url(&url).unwrap_or(provider);
                    if let Err(e) = open_url_tab(
                        &config_path,
                        page_provider,
                        &url,
                        is_headless,
                        command_verbose,
                    ) {
                        eprintln!("Error opening URL: {}", e);
                        std::process::exit(1);
                    }

                    match copy_latest_markdown(&config_path, page_provider) {
                        Ok(markdown) => {
                            if let Some(ref output_path) = cli.output {
                                let _ = std::fs::write(output_path, &markdown).map_err(|e| {
                                    eprintln!("Error writing output file: {}", e);
                                    std::process::exit(1);
                                });
                            }
                            if let Err(e) = render_markdown(&markdown, use_glow) {
                                eprintln!("Error rendering Markdown: {}", e);
                                std::process::exit(1);
                            }
                            if let Err(e) = download_images_from_latest_message(
                                &config_path,
                                page_provider,
                                cli.image_output.as_deref(),
                                Duration::from_secs(cli.timeout),
                                None,
                                command_verbose,
                            ) {
                                report_image_download_error(&e, cli.image_output.is_some());
                            }
                        }
                        Err(e) => {
                            eprintln!("Error copying latest response Markdown: {}", e);
                            std::process::exit(1);
                        }
                    }
                } else {
                    if let Err(e) = ensure_provider_tab(
                        &config_path,
                        provider,
                        false,
                        is_headless,
                        command_verbose,
                    ) {
                        eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                        std::process::exit(1);
                    }
                    println!("Successfully opened {}!", provider.display_name());
                }
                return Ok(());
            }
            Commands::Get { url, .. } => {
                let mut page_provider = provider;
                if let Some(url) = url {
                    page_provider = Provider::from_url(&url).unwrap_or(provider);
                    if let Err(e) = open_url_tab(
                        &config_path,
                        page_provider,
                        &url,
                        is_headless,
                        command_verbose,
                    ) {
                        eprintln!("Error opening URL: {}", e);
                        std::process::exit(1);
                    }
                } else {
                    if let Err(e) = ensure_provider_tab(
                        &config_path,
                        provider,
                        false,
                        is_headless,
                        command_verbose,
                    ) {
                        eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                        std::process::exit(1);
                    }
                }

                match copy_latest_markdown(&config_path, page_provider) {
                    Ok(markdown) => {
                        if let Some(ref output_path) = cli.output {
                            let _ = std::fs::write(output_path, &markdown).map_err(|e| {
                                eprintln!("Error writing output file: {}", e);
                                std::process::exit(1);
                            });
                        }
                        if let Err(e) = render_markdown(&markdown, use_glow) {
                            eprintln!("Error rendering Markdown: {}", e);
                            std::process::exit(1);
                        }
                        if let Err(e) = download_images_from_latest_message(
                            &config_path,
                            page_provider,
                            cli.image_output.as_deref(),
                            Duration::from_secs(cli.timeout),
                            None,
                            command_verbose,
                        ) {
                            report_image_download_error(&e, cli.image_output.is_some());
                        }
                    }
                    Err(e) => {
                        eprintln!("Error copying latest response Markdown: {}", e);
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            Commands::Login => {
                if let Err(e) =
                    ensure_provider_tab(&config_path, provider, false, is_headless, command_verbose)
                {
                    eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                    std::process::exit(1);
                }
                println!("\n========================================================");
                println!("Please complete the login manually in the Chrome window.");
                println!("The tool will automatically detect when login is complete every second.");
                println!("========================================================\n");

                let (login_state, timed_out) =
                    wait_for_login_completion(&config_path, provider, cli.timeout, command_verbose);

                match (login_state, timed_out) {
                    (LoginState::LoggedIn, _) => println!(
                        "Success: Logged in successfully! You can now use the `ask-bridge` command."
                    ),
                    (LoginState::LoggedOut, true) => println!(
                        "Warning: Login timeout reached ({} seconds). Login still appears incomplete.",
                        cli.timeout
                    ),
                    (LoginState::Unknown, true) => println!(
                        "Warning: Timeout reached ({} seconds). Login status is still unknown; please verify manually.",
                        cli.timeout
                    ),
                    (LoginState::LoggedOut, false) | (LoginState::Unknown, false) => println!(
                        "Warning: Login status changed while waiting. Please verify the result and rerun if needed."
                    ),
                }
                if command_verbose {
                    match effective_chrome_profile_path(&browser_settings) {
                        Ok(profile_path) => print_chrome_diagnostics(&profile_path),
                        Err(e) => eprintln!("Warning: Failed to locate Chrome profile: {}", e),
                    }
                }
                return Ok(());
            }
            Commands::Close => unreachable!("close command is handled before Chrome startup"),
            Commands::Config => unreachable!("config command is handled before Chrome startup"),
            Commands::Update => unreachable!("update command is handled before Chrome startup"),
            Commands::Dump => {
                let list_res = call_mcp_tool(&config_path, "list_pages", serde_json::json!({}))?;
                println!("All pages: {:?}", list_res);
                if let Err(e) =
                    ensure_provider_tab(&config_path, provider, false, is_headless, command_verbose)
                {
                    eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                    std::process::exit(1);
                }
                let url_res = call_mcp_tool(
                    &config_path,
                    "evaluate_script",
                    serde_json::json!({
                        "function": "() => window.location.href"
                    }),
                )?;
                println!("Current page URL: {:?}", parse_script_result(&url_res));
                let res = call_mcp_tool(
                    &config_path,
                    "evaluate_script",
                    serde_json::json!({
                        "function": "() => document.body.innerHTML"
                    }),
                )?;
                let html = parse_script_result(&res)?
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                std::fs::create_dir_all("target").unwrap();
                std::fs::write("target/dump.html", html)?;
                println!("Dumped HTML to target/dump.html");
                return Ok(());
            }
            Commands::Screenshot => {
                if let Err(e) =
                    ensure_provider_tab(&config_path, provider, false, is_headless, command_verbose)
                {
                    eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
                    std::process::exit(1);
                }
                let res = call_mcp_tool(&config_path, "take_screenshot", serde_json::json!({}))?;

                let mut saved = false;
                if let Some(arr) = res.get("content").and_then(|c| c.as_array()) {
                    for item in arr {
                        if let Some(data) = item
                            .get("type")
                            .filter(|t| t.as_str() == Some("image"))
                            .and_then(|_| item.get("data"))
                            .and_then(|d| d.as_str())
                        {
                            use base64::{Engine as _, engine::general_purpose::STANDARD};
                            match STANDARD.decode(data.trim()) {
                                Ok(bytes) => {
                                    std::fs::create_dir_all("target").unwrap();
                                    std::fs::write("target/screenshot.png", bytes)?;
                                    println!("Saved screenshot to target/screenshot.png");
                                    saved = true;
                                    break;
                                }
                                Err(e) => {
                                    eprintln!("Failed to decode base64 image data: {}", e);
                                }
                            }
                        }
                    }
                }
                if !saved {
                    eprintln!(
                        "Could not find any image item in the tool response content. Full response: {:?}",
                        res
                    );
                }
                return Ok(());
            }
        }
    }

    // Read prompt from arguments and optionally append piped stdin content.
    let mut stdin_prompt = String::new();

    // Check if stdin is a pipe (not a tty)
    if !std::io::stdin().is_terminal() {
        let (probe_rx, data_rx) = spawn_stdin_reader();
        stdin_prompt =
            recv_piped_stdin(&probe_rx, &data_rx, STDIN_PIPE_GRACE, cli.prompt.is_some())?;
    }

    let prompt = match cli.prompt {
        Some(mut p) => {
            if !stdin_prompt.is_empty() {
                p.push_str("\n\n");
                p.push_str(&stdin_prompt);
            }
            p
        }
        None => stdin_prompt,
    };

    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        // No prompt and no command, print help
        let mut cmd = Cli::command();
        if let Some(version) = cmd.get_version() {
            println!("ask-bridge {}", version);
        } else {
            println!("ask-bridge {}", env!("CARGO_PKG_VERSION"));
        }
        cmd.print_help()?;
        println!();
        std::process::exit(0);
    }

    if let Some((session_provider, session_url)) = &session_target {
        if let Err(e) = open_url_tab(
            &config_path,
            *session_provider,
            session_url,
            is_headless,
            command_verbose,
        ) {
            eprintln!(
                "Error opening {} session: {}",
                session_provider.display_name(),
                e
            );
            std::process::exit(1);
        }
    } else if let Err(e) = ensure_provider_tab_with_url(
        &config_path,
        provider,
        cli.new || cli.temporary,
        is_headless,
        command_verbose,
        if cli.temporary {
            provider.temporary_start_url()
        } else {
            provider.home_url()
        },
    ) {
        eprintln!("Error ensuring {} tab: {}", provider.display_name(), e);
        std::process::exit(1);
    }

    // Show attached images in the terminal before sending
    if !cli.images.is_empty() {
        for img_path in &cli.images {
            display_image_in_terminal(img_path);
        }
    }

    // Verify login
    match check_login_status(&config_path, provider, command_verbose) {
        Ok(LoginState::LoggedOut) => {
            eprintln!(
                "\nError: You are not logged in to {}.",
                provider.display_name()
            );
            eprintln!(
                "Please run `ask-bridge --provider {} login` to log in manually first, and then run your query again.\n",
                provider
            );
            std::process::exit(1);
        }
        Ok(LoginState::Unknown) => {
            eprintln!(
                "Warning: Could not confirm the {} account menu. Attempting to proceed...",
                provider.display_name()
            );
        }
        Ok(LoginState::LoggedIn) => {}
        Err(e) if command_verbose => {
            eprintln!(
                "Warning: Failed to verify login status: {}. Attempting to proceed...",
                e
            );
        }
        Err(_) => {}
    }

    if provider == Provider::ChatGpt
        && let Err(e) = ensure_chatgpt_chat_mode(&config_path, command_verbose)
    {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }

    // Temporary chats must be confirmed before anything is typed or
    // uploaded; failing here aborts the run without sending the prompt.
    if cli.temporary
        && let Err(e) = ensure_temporary_chat(&config_path, provider, command_verbose)
    {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }

    // Switch model if requested (before uploading attachments / typing the prompt)
    if let Some(m) = &selection_plan.model
        && let Err(e) = switch_model(&config_path, provider, m, command_verbose)
    {
        eprintln!("Error switching model: {}", e);
        std::process::exit(1);
    }
    if let Some(reasoning) = selection_plan.reasoning
        && let Err(e) = switch_reasoning(&config_path, provider, reasoning, command_verbose)
    {
        eprintln!("Error switching reasoning: {}", e);
        std::process::exit(1);
    }

    // Upload any attached images/files before counting messages (so the UI is ready)
    if (!cli.images.is_empty() || !cli.files.is_empty())
        && let Err(e) = upload_attachments_to_provider(
            &config_path,
            provider,
            &cli.images,
            &cli.files,
            command_verbose,
        )
    {
        eprintln!("Error attaching images/files: {}", e);
        std::process::exit(1);
    }

    // Get initial number of assistant messages before submitting the prompt
    let assistant_selector = serde_json::to_string(provider.assistant_selector())
        .map_err(|e| format!("Failed to serialize assistant selector: {}", e))?;
    let count_res = call_mcp_tool(
        &config_path,
        "evaluate_script",
        serde_json::json!({
            "function": format!("() => document.querySelectorAll({}).length", assistant_selector)
        }),
    )?;
    let initial_assistant_count = parse_script_result(&count_res)
        .ok()
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;

    if command_verbose {
        println!("Setting prompt text and submitting...");
    }
    let status = submit_prompt_to_provider(&config_path, provider, &prompt, command_verbose)
        .map_err(|e| format!("Text entry or submission failed: {}", e))?;

    if command_verbose {
        println!("Prompt submitted successfully: {}", status);
    }

    if command_verbose {
        println!("Waiting for {} response...", provider.display_name());
    }

    let response_wait_started_at = Instant::now();
    let mut last_markdown = String::new();
    let mut finished = false;
    let mut wait_cycles = 0;
    let mut stable_done_checks = 0;
    let mut last_image_progress: Option<u8> = None;
    let mut image_response_state = ChatGptImageResponseState::default();
    let spinner_frames = vec!["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let mut spinner_idx = 0;
    let response_wait_timeout = Duration::from_secs(cli.timeout);

    let max_wait_cycles: usize =
        usize::try_from(cli.timeout.saturating_mul(10)).unwrap_or(usize::MAX);
    while !finished
        && wait_cycles < max_wait_cycles
        && response_wait_started_at.elapsed() < response_wait_timeout
    {
        // Keep both a cycle guard and an elapsed-time guard. MCP calls can
        // take longer than one polling interval, so cycles alone do not bound
        // the user's wall-clock timeout.
        if is_terminal {
            let frame = spinner_frames[spinner_idx % spinner_frames.len()];
            if let Some(progress) = last_image_progress {
                print!(
                    "\r\x1b[K\x1b[1;36m{}\x1b[0m 正在等待 {} 回應... 圖片 {}%",
                    frame,
                    provider.display_name(),
                    progress
                );
            } else {
                print!(
                    "\r\x1b[K\x1b[1;36m{}\x1b[0m 正在等待 {} 回應...",
                    frame,
                    provider.display_name()
                );
            }
            io::stdout().flush()?;
            spinner_idx += 1;
        }

        if wait_cycles % 5 == 0 {
            let stop_selectors = provider.stop_button_selectors_json();
            let assistant_selector = serde_json::to_string(provider.assistant_selector())
                .map_err(|e| format!("Failed to serialize assistant selector: {}", e))?;
            let image_progress_helper = include_str!("image-progress.cjs");
            let response_check_js = r###"() => {
                    __IMAGE_PROGRESS_HELPER__
                    const stopSelectors = __STOP_SELECTORS__;
                    const isVisible = (el) => {
                        if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
                        const style = window.getComputedStyle(el);
                        if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                        const rect = el.getBoundingClientRect();
                        return rect.width > 0 && rect.height > 0;
                    };
                    const stopButton = stopSelectors.map((selector) => document.querySelector(selector)).find(isVisible);
                    const messages = document.querySelectorAll(__ASSISTANT_SELECTOR__);
                    const rawIsNew = messages.length > __INITIAL_COUNT__;
                    const progress = __CHATGPT_PROGRESS__
                        ? globalThis.AskBridgeImageProgress.inspectActiveImageProgress({
                            assistantSelector: __ASSISTANT_SELECTOR__,
                            initialAssistantCount: __INITIAL_COUNT__
                        })
                        : {
                            isNew: rawIsNew,
                            markerPresent: false,
                            progress: null,
                            progressState: 'none',
                            candidateCount: 0,
                            readyCount: 0,
                            allReady: false
                        };
                    const isNew = __CHATGPT_PROGRESS__ ? progress.isNew : rawIsNew;
                    const progressPending = __CHATGPT_PROGRESS__ && progress.markerPresent &&
                        (progress.progress == null || progress.progress < 100);
                    const progressAt100 = __CHATGPT_PROGRESS__ &&
                        progress.markerPresent && progress.progress === 100;
                    const progressBlocksCompletion = __CHATGPT_PROGRESS__ &&
                        globalThis.AskBridgeImageProgress.progressBlocksCompletion(progress);

                    if (isVisible(stopButton) || progressBlocksCompletion) {
                        return {
                            status: "generating",
                            isNew: isNew,
                            imageProgress: progress.progress,
                            imageProgressState: progress.progressState,
                            imageProgressMarkerPresent: progress.markerPresent,
                            imageCandidateCount: progress.candidateCount,
                            imageReadyCount: progress.readyCount
                        };
                    }

                    // ChatGPT marks a streaming turn as in_progress until the
                    // final answer is complete.
                    const turnStates = document.querySelectorAll('[data-talvt-turn-state]');
                    const latestTurnState = turnStates.length > 0
                        ? turnStates[turnStates.length - 1].getAttribute('data-talvt-turn-state')
                        : '';
                    if (latestTurnState === 'in_progress') {
                        return { status: "generating", isNew: isNew };
                    }

                    if (isNew) {
                        return {
                            status: "done",
                            isNew: isNew,
                            imageProgress: progress.progress,
                            imageProgressState: progress.progressState,
                            imageProgressMarkerPresent: progress.markerPresent,
                            imageCandidateCount: progress.candidateCount,
                            imageReadyCount: progress.readyCount
                        };
                    }
                    
                    return {
                        status: "waiting",
                        isNew: isNew,
                        imageProgress: progress.progress,
                        imageProgressState: progress.progressState,
                        imageProgressMarkerPresent: progress.markerPresent,
                        imageCandidateCount: progress.candidateCount,
                        imageReadyCount: progress.readyCount
                    };
                }"###
            .replace("__IMAGE_PROGRESS_HELPER__", image_progress_helper)
            .replace("__STOP_SELECTORS__", stop_selectors)
            .replace("__ASSISTANT_SELECTOR__", &assistant_selector)
            .replace("__INITIAL_COUNT__", &initial_assistant_count.to_string())
            .replace("__CHATGPT_PROGRESS__", if provider == Provider::ChatGpt { "true" } else { "false" });
            let check_res = match call_mcp_tool(
                &config_path,
                "evaluate_script",
                serde_json::json!({
                    "function": response_check_js
                }),
            ) {
                Ok(res) => res,
                Err(e) => {
                    stable_done_checks = 0;
                    if command_verbose {
                        eprintln!(
                            "Warning: Failed to poll {} response: {}",
                            provider.display_name(),
                            e
                        );
                    }
                    let remaining =
                        response_wait_timeout.saturating_sub(response_wait_started_at.elapsed());
                    if remaining.is_zero() {
                        break;
                    }
                    thread::sleep(std::cmp::min(Duration::from_millis(100), remaining));
                    wait_cycles += 1;
                    continue;
                }
            };

            if response_wait_started_at.elapsed() >= response_wait_timeout {
                break;
            }

            if let Ok(parsed) = parse_script_result(&check_res) {
                let status = parsed["status"].as_str().unwrap_or("waiting");
                let is_new = parsed["isNew"].as_bool().unwrap_or(false);
                if provider == Provider::ChatGpt {
                    image_response_state.observe(&parsed);
                    let progress = parsed["imageProgress"]
                        .as_u64()
                        .and_then(|value| u8::try_from(value).ok());
                    if progress != last_image_progress {
                        if command_verbose {
                            if is_terminal {
                                print!("\r\x1b[K");
                            }
                            if let Some(value) = progress {
                                println!("ChatGPT 圖片生成進度：{}%", value);
                            } else if last_image_progress.is_some() {
                                println!("ChatGPT 圖片生成進度標記已消失，等待圖片載入完成...");
                            }
                        }
                        last_image_progress = progress;
                    }
                }

                if status == "done" && is_new {
                    stable_done_checks += 1;
                    if stable_done_checks >= 3 {
                        finished = true;
                    }
                } else {
                    stable_done_checks = 0;
                }
            } else {
                stable_done_checks = 0;
            }
        }

        let remaining = response_wait_timeout.saturating_sub(response_wait_started_at.elapsed());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(std::cmp::min(Duration::from_millis(100), remaining));
        wait_cycles += 1;
    }

    if is_terminal {
        print!("\r\x1b[K");
        io::stdout().flush()?;
    }

    if !finished {
        eprintln!(
            "\nWarning: Output stream did not complete within the timeout period ({} seconds).",
            cli.timeout
        );
    }

    if finished {
        if command_verbose {
            println!(
                "Copying final response from {} toolbar...",
                provider.display_name()
            );
        }
        match copy_latest_markdown(&config_path, provider) {
            Ok(content) => {
                last_markdown = content;
            }
            Err(e) => {
                eprintln!(
                    "Error copying response from {} toolbar: {}",
                    provider.display_name(),
                    e
                );
            }
        }
    }

    if let Err(e) = render_markdown(&last_markdown, use_glow) {
        eprintln!("Error rendering Markdown: {}", e);
    }

    let mut image_download_error = None;
    if finished {
        let image_wait_timeout =
            Duration::from_secs(cli.timeout).saturating_sub(response_wait_started_at.elapsed());
        if let Err(e) = download_images_from_latest_message(
            &config_path,
            provider,
            cli.image_output.as_deref(),
            image_wait_timeout,
            Some(initial_assistant_count),
            command_verbose,
        ) {
            image_download_error = Some(e);
        }
    }

    // Print the URL link of the current conversation thread
    let url_opt = call_mcp_tool(
        &config_path,
        "evaluate_script",
        serde_json::json!({
            "function": "() => window.location.href"
        }),
    )
    .ok()
    .and_then(|url_val| parse_script_result(&url_val).ok())
    .and_then(|u| u.as_str().map(|s| s.to_string()));

    if let Some(url) = url_opt {
        if is_terminal {
            println!("\n🌐 \x1b[1mThread Link:\x1b[0m \x1b[4;36m{}\x1b[0m", url);
        } else {
            println!("\nThread Link: {}", url);
        }
    }

    image_response_state.ensure_completed(finished)?;

    // Write the Markdown reply before reporting any image failure, so a
    // failed image scan can never discard a completed response (issue #35).
    if let Some(ref output_path) = cli.output {
        if let Err(e) = std::fs::write(output_path, &last_markdown) {
            eprintln!("Error writing output file: {}", e);
        } else if command_verbose {
            println!("Successfully wrote Markdown response to {}", output_path);
        }
    }

    if let Some(error) = image_download_error {
        report_image_download_error(&error, cli.image_output.is_some());
    }

    Ok(())
}

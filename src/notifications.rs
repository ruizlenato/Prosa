use std::sync::{Arc, OnceLock};

use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::{IPropertyValue, TypedEventHandler};
use windows::UI::Notifications::{
    ToastActivatedEventArgs, ToastNotification, ToastNotificationManager,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegSetValueExW,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, SW_RESTORE, SetForegroundWindow,
    ShowWindow,
};
use windows::core::{HSTRING, IInspectable, Interface, w};

const APP_ID: &str = "Prosa";
const NOTIFICATION_SOUND: &str = "ms-winsoundevent:Notification.IM";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotificationAction {
    OpenChat(String),
    Reply { chat_jid: String, text: String },
    MarkRead(String),
}

type ActionHandler = Arc<dyn Fn(NotificationAction) + Send + Sync>;

static ACTION_HANDLER: OnceLock<ActionHandler> = OnceLock::new();
static INITIALIZED: OnceLock<()> = OnceLock::new();

fn encode_wide_nul(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn register_aumid() {
    let subkey = encode_wide_nul(r"Software\Classes\AppUserModelId\Prosa");
    let display_name_key = encode_wide_nul("DisplayName");
    let display_name_val = encode_wide_nul("Prosa");
    let bg_key = encode_wide_nul("IconBackgroundColor");
    let bg_val = encode_wide_nul("FF1DAA61");

    let mut hkey = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(subkey.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if status.is_err() {
        return;
    }

    unsafe {
        let name_bytes = std::slice::from_raw_parts(
            display_name_val.as_ptr().cast::<u8>(),
            display_name_val.len() * 2,
        );
        let _ = RegSetValueExW(
            hkey,
            windows::core::PCWSTR(display_name_key.as_ptr()),
            Some(0),
            REG_SZ,
            Some(name_bytes),
        );
        let bg_bytes =
            std::slice::from_raw_parts(bg_val.as_ptr().cast::<u8>(), bg_val.len() * 2);
        let _ = RegSetValueExW(
            hkey,
            windows::core::PCWSTR(bg_key.as_ptr()),
            Some(0),
            REG_SZ,
            Some(bg_bytes),
        );
        let _ = RegCloseKey(hkey);
    }
}

pub fn init(on_action: ActionHandler) {
    let _ = ACTION_HANDLER.set(on_action);
    INITIALIZED.get_or_init(register_aumid);
}

pub fn is_app_foreground() -> bool {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid == std::process::id()
}

pub fn focus_main_window() {
    unsafe {
        if let Ok(hwnd) = FindWindowW(None, w!("Prosa")) {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

pub fn toast_key(raw: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in raw.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn build_message_toast_xml(
    chat_jid: &str,
    title: &str,
    body: &str,
    avatar_uri: Option<&str>,
) -> String {
    let encoded_chat = xml_escape(&percent_encode(chat_jid));
    let launch_args = format!("action=open&amp;chat={encoded_chat}");
    let reply_args = format!("action=reply&amp;chat={encoded_chat}");
    let read_args = format!("action=read&amp;chat={encoded_chat}");
    let logo = avatar_uri
        .filter(|uri| !uri.is_empty())
        .map(|uri| {
            format!(
                "<image placement='appLogoOverride' hint-crop='circle' src='{}'/>",
                xml_escape(uri)
            )
        })
        .unwrap_or_default();

    format!(
        "<toast launch='{launch_args}'>\
<visual><binding template='ToastGeneric'>\
<text hint-maxLines='1'>{}</text>\
<text>{}</text>\
{logo}\
</binding></visual>\
<actions>\
<input id='reply' type='text' placeHolderContent='Type a reply'/>\
<action content='Send' arguments='{reply_args}' hint-inputId='reply' activationType='foreground'/>\
<action content='Mark as read' arguments='{read_args}' activationType='foreground'/>\
</actions>\
<audio src='{NOTIFICATION_SOUND}'/>\
</toast>",
        xml_escape(title),
        xml_escape(body),
    )
}

pub fn parse_activation(arguments: &str, reply_input: Option<&str>) -> Option<NotificationAction> {
    let mut action = None;
    let mut chat = None;
    for pair in arguments.split('&') {
        if let Some((key, val)) = pair.split_once('=') {
            match key {
                "action" => action = Some(val),
                "chat" => chat = Some(percent_decode(val)),
                _ => {}
            }
        }
    }
    let chat_jid = chat.filter(|s| !s.is_empty())?;
    match action {
        Some("open") => Some(NotificationAction::OpenChat(chat_jid)),
        Some("reply") => {
            let text = reply_input?.trim().to_string();
            (!text.is_empty()).then_some(NotificationAction::Reply { chat_jid, text })
        }
        Some("read") => Some(NotificationAction::MarkRead(chat_jid)),
        _ => None,
    }
}

fn ensure_winrt() {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

pub fn show_message(
    chat_jid: &str,
    message_id: &str,
    title: &str,
    body: &str,
    avatar_uri: Option<&str>,
) {
    if INITIALIZED.get().is_none() {
        return;
    }
    ensure_winrt();

    let result: windows::core::Result<()> = (|| {
        let xml = build_message_toast_xml(chat_jid, title, body, avatar_uri);
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        toast.SetGroup(&HSTRING::from(toast_key(chat_jid)))?;
        toast.SetTag(&HSTRING::from(toast_key(message_id)))?;

        let handler = TypedEventHandler::<ToastNotification, IInspectable>::new(
            move |_sender, args| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let Ok(activated) = args.cast::<ToastActivatedEventArgs>() else {
                    return Ok(());
                };
                let arguments = activated
                    .Arguments()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                let reply_input = activated
                    .UserInput()
                    .ok()
                    .and_then(|inputs| inputs.Lookup(&HSTRING::from("reply")).ok())
                    .and_then(|value| value.cast::<IPropertyValue>().ok())
                    .and_then(|prop| prop.GetString().ok())
                    .map(|s| s.to_string_lossy());
                if let Some(action) = parse_activation(&arguments, reply_input.as_deref()) {
                    if matches!(action, NotificationAction::OpenChat(_)) {
                        focus_main_window();
                    }
                    if let Some(cb) = ACTION_HANDLER.get() {
                        cb(action);
                    }
                }
                Ok(())
            },
        );
        let _ = toast.Activated(&handler)?;

        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?;
        notifier.Show(&toast)?;
        Ok(())
    })();

    if let Err(err) = result {
        tracing::debug!(error = %err, "Failed to show toast notification");
    }
}

pub fn clear_chat(chat_jid: &str) {
    if INITIALIZED.get().is_none() {
        return;
    }
    ensure_winrt();
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.RemoveGroupWithId(&HSTRING::from(toast_key(chat_jid)), &HSTRING::from(APP_ID));
    }
}

pub fn clear_all() {
    if INITIALIZED.get().is_none() {
        return;
    }
    ensure_winrt();
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.ClearWithId(&HSTRING::from(APP_ID));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_key_is_deterministic_and_16_chars() {
        let a = toast_key("5511999887766@s.whatsapp.net");
        let b = toast_key("5511999887766@s.whatsapp.net");
        let c = toast_key("120363000000000001@g.us");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn build_message_toast_xml_escapes_fields_and_uses_windows_sound() {
        let xml = build_message_toast_xml(
            "5511999887766@s.whatsapp.net",
            "Ana & <Bob>",
            "Say \"hi\" 'now'",
            Some("file:///C:/a&b/pic.jpg"),
        );
        assert!(xml.contains("Ana &amp; &lt;Bob&gt;"));
        assert!(xml.contains("Say &quot;hi&quot; &apos;now&apos;"));
        assert!(xml.contains("file:///C:/a&amp;b/pic.jpg"));
        assert!(xml.contains("action=open&amp;chat=5511999887766%40s.whatsapp.net"));
        assert!(xml.contains("action=reply&amp;chat=5511999887766%40s.whatsapp.net"));
        assert!(xml.contains("action=read&amp;chat=5511999887766%40s.whatsapp.net"));
        assert!(xml.contains("<audio src='ms-winsoundevent:Notification.IM'/>"));
    }

    #[test]
    fn parse_activation_handles_open_reply_and_mark_read() {
        assert_eq!(
            parse_activation("action=open&chat=5511999887766%40s.whatsapp.net", None),
            Some(NotificationAction::OpenChat(
                "5511999887766@s.whatsapp.net".to_string()
            ))
        );
        assert_eq!(
            parse_activation(
                "action=reply&chat=5511999887766%40s.whatsapp.net",
                Some("  hello  ")
            ),
            Some(NotificationAction::Reply {
                chat_jid: "5511999887766@s.whatsapp.net".to_string(),
                text: "hello".to_string()
            })
        );
        assert_eq!(
            parse_activation(
                "action=reply&chat=5511999887766%40s.whatsapp.net",
                Some("   ")
            ),
            None
        );
        assert_eq!(
            parse_activation("action=read&chat=120363000000000001%40g.us", None),
            Some(NotificationAction::MarkRead(
                "120363000000000001@g.us".to_string()
            ))
        );
        assert_eq!(parse_activation("action=unknown&chat=x", None), None);
    }
}

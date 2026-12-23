use std::{
    io,
    sync::mpsc::{self, SyncSender},
    thread,
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::HWND,
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        },
        UI::{
            Shell::{
                IUserNotification2, UserNotification, NIIF_INFO, NIIF_NOSOUND,
                NIIF_RESPECT_QUIET_TIME,
            },
            WindowsAndMessaging::{IsIconic, IsWindow, IsWindowVisible},
        },
    },
};

const QUEUE_CAPACITY: usize = 8;
const BALLOON_DURATION_MS: u32 = 5_000;
const MAX_TEXT_UNITS: usize = 255;

pub fn start(window_handle: isize) -> io::Result<SyncSender<String>> {
    let (sender, receiver) = mpsc::sync_channel::<String>(QUEUE_CAPACITY);
    thread::Builder::new()
        .name("playlist-notifications".into())
        .spawn(move || {
            // The blocking Shell call and its COM apartment are confined to this thread.
            if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
                return;
            }
            let window = HWND(window_handle as _);
            for message in receiver {
                let ready_for_desktop = unsafe {
                    IsWindow(Some(window)).as_bool()
                        && (!IsWindowVisible(window).as_bool() || IsIconic(window).as_bool())
                };
                if ready_for_desktop {
                    let _ = show_balloon(&message);
                }
            }
            unsafe { CoUninitialize() };
        })?;
    Ok(sender)
}

fn show_balloon(message: &str) -> windows::core::Result<()> {
    let text = balloon_text(message);
    // The UTF-16 strings stay valid through the call, and the COM object is used
    // only on the worker thread that initialized COM.
    unsafe {
        let balloon: IUserNotification2 =
            CoCreateInstance(&UserNotification, None, CLSCTX_INPROC_SERVER)?;
        balloon.SetBalloonInfo(
            w!("播放列表监控"),
            PCWSTR(text.as_ptr()),
            (NIIF_INFO | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME).0,
        )?;
        balloon.SetBalloonRetry(BALLOON_DURATION_MS, 0, 0)?;
        balloon.Show(None, BALLOON_DURATION_MS, None)
    }
}

fn balloon_text(message: &str) -> Vec<u16> {
    let mut text = Vec::new();
    for character in message.chars() {
        let character = if character == '\0' { ' ' } else { character };
        let mut units = [0; 2];
        let encoded = character.encode_utf16(&mut units);
        if text.len() + encoded.len() > MAX_TEXT_UNITS {
            break;
        }
        text.extend_from_slice(encoded);
    }
    text.push(0);
    text
}

#[cfg(test)]
mod tests {
    use super::balloon_text;

    #[test]
    fn balloon_text_terminates_without_splitting_a_surrogate_pair() {
        let prefix = "播".repeat(254);
        let text = balloon_text(&format!("{prefix}🔔多余"));

        assert_eq!(text.len(), 255);
        assert_eq!(text.last(), Some(&0));
        assert_eq!(String::from_utf16(&text[..254]).unwrap(), prefix);
    }

    #[test]
    fn balloon_text_keeps_text_after_embedded_null() {
        let text = balloon_text("Cookies\0已失效");

        assert_eq!(
            String::from_utf16(&text[..text.len() - 1]).unwrap(),
            "Cookies 已失效"
        );
        assert_eq!(text.last(), Some(&0));
    }
}

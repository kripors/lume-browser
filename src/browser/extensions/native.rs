//! Chrome native messaging: an extension talks to a program installed on
//! this Mac over its stdin and stdout. Only programs registered for Chrome
//! that name the extension in their manifest are started.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{
    NSData, NSError, NSJSONReadingOptions, NSJSONSerialization, NSJSONWritingOptions,
    NSOperationQueue,
};
use objc2_web_kit::WKWebExtensionMessagePort;

/// Chrome's own limit for one message from the program.
const MAX_MESSAGE: usize = 1024 * 1024;

/// How long a program may take to leave once its input is closed.
const EXIT_GRACE: Duration = Duration::from_secs(2);

struct Host {
    port: Retained<WKWebExtensionMessagePort>,
    /// Dropping it closes the program's input, which tells it to leave.
    _input: mpsc::Sender<Vec<u8>>,
}

thread_local! {
    static HOSTS: RefCell<HashMap<u64, Host>> = RefCell::default();
    static NEXT: RefCell<u64> = const { RefCell::new(0) };
}

/// Start the program `port` asks for and pass messages both ways.
pub fn connect(port: &WKWebExtensionMessagePort, extension: &str) -> Result<()> {
    let name = unsafe { port.applicationIdentifier() }.context("no program named")?;
    let program = find(&name.to_string(), extension)?;
    let mut child = Command::new(&program)
        .arg(format!("chrome-extension://{extension}/"))
        .current_dir(program.parent().unwrap_or(Path::new("/")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().context("no input")?;
    let mut stdout = child.stdout.take().context("no output")?;

    let id = NEXT.with_borrow_mut(|n| {
        *n += 1;
        *n
    });
    let (input, messages) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        for message in messages {
            let length = (message.len() as u32).to_le_bytes();
            let sent = stdin
                .write_all(&length)
                .and_then(|()| stdin.write_all(&message))
                .and_then(|()| stdin.flush());
            if sent.is_err() {
                break;
            }
        }
        drop(stdin);
        std::thread::sleep(EXIT_GRACE);
        let _ = child.kill();
        let _ = child.wait();
    });
    std::thread::spawn(move || {
        while let Some(message) = read_message(&mut stdout) {
            on_main(move || deliver(id, &message));
        }
        on_main(move || close(id));
    });

    let to_program = input.clone();
    let on_message = RcBlock::new(move |message: *mut AnyObject, _: *mut NSError| {
        let Some(message) = (unsafe { message.as_ref() }) else {
            return;
        };
        let json = unsafe {
            NSJSONSerialization::dataWithJSONObject_options_error(
                message,
                NSJSONWritingOptions::FragmentsAllowed,
            )
        };
        if let Ok(json) = json {
            let _ = to_program.send(json.to_vec());
        }
    });
    let on_disconnect = RcBlock::new(move |_: *mut NSError| close(id));
    unsafe {
        port.setMessageHandler(Some(&on_message));
        port.setDisconnectHandler(Some(&on_disconnect));
    }
    HOSTS.with_borrow_mut(|hosts| {
        hosts.insert(
            id,
            Host {
                port: unsafe { Retained::retain(std::ptr::from_ref(port).cast_mut()) }
                    .expect("a reference is never null"),
                _input: input,
            },
        )
    });
    Ok(())
}

fn on_main(task: impl Fn() + Send + 'static) {
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&RcBlock::new(task)) };
}

fn deliver(id: u64, message: &[u8]) {
    let Some(port) = HOSTS.with_borrow(|hosts| hosts.get(&id).map(|h| h.port.clone())) else {
        return;
    };
    let json = {
        NSJSONSerialization::JSONObjectWithData_options_error(
            &NSData::with_bytes(message),
            NSJSONReadingOptions::FragmentsAllowed,
        )
    };
    match json {
        Ok(json) => unsafe { port.sendMessage_completionHandler(Some(&json), None) },
        Err(_) => close(id),
    }
}

/// Either side is gone.
fn close(id: u64) {
    let Some(host) = HOSTS.with_borrow_mut(|hosts| hosts.remove(&id)) else {
        return;
    };
    unsafe {
        // The message handler holds the other sender to the program.
        host.port.setMessageHandler(None);
        if !host.port.isDisconnected() {
            host.port.disconnect();
        }
    }
}

/// `None` when the program closed its output or broke the protocol.
fn read_message(from: &mut impl Read) -> Option<Vec<u8>> {
    let mut length = [0; 4];
    from.read_exact(&mut length).ok()?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE {
        return None;
    }
    let mut message = vec![0; length];
    from.read_exact(&mut message).ok()?;
    Some(message)
}

fn find(name: &str, extension: &str) -> Result<PathBuf> {
    // The extension picks the name and it becomes part of a path.
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_'),
        "bad program name"
    );
    let user = dirs::data_dir().map(|d| d.join("Google/Chrome/NativeMessagingHosts"));
    let system = PathBuf::from("/Library/Google/Chrome/NativeMessagingHosts");
    let manifest = user
        .into_iter()
        .chain([system])
        .find_map(|dir| std::fs::read_to_string(dir.join(format!("{name}.json"))).ok())
        .context("program not installed")?;
    allowed_program(&manifest, name, extension)
}

fn allowed_program(manifest: &str, name: &str, extension: &str) -> Result<PathBuf> {
    let manifest: serde_json::Value = serde_json::from_str(manifest)?;
    ensure!(
        manifest["name"] == name && manifest["type"] == "stdio",
        "manifest does not match"
    );
    let origin = format!("chrome-extension://{extension}/");
    ensure!(
        manifest["allowed_origins"]
            .as_array()
            .is_some_and(|all| all.iter().any(|o| *o == origin)),
        "program does not allow this extension"
    );
    let path = PathBuf::from(manifest["path"].as_str().context("no path")?);
    ensure!(path.is_absolute(), "path is not absolute");
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_programs_that_name_the_extension_are_started() {
        let manifest = r#"{"name":"com.a.b","type":"stdio","path":"/Applications/A.app/a",
            "allowed_origins":["chrome-extension://good/"]}"#;
        assert_eq!(
            allowed_program(manifest, "com.a.b", "good").unwrap(),
            PathBuf::from("/Applications/A.app/a")
        );
        assert!(allowed_program(manifest, "com.a.b", "evil").is_err());
        assert!(allowed_program(manifest, "com.other", "good").is_err());
        let relative = manifest.replace("/Applications/A.app/a", "../a");
        assert!(allowed_program(&relative, "com.a.b", "good").is_err());
        assert!(find("../../etc/x", "good").is_err());
    }

    #[test]
    fn messages_are_read_whole_and_broken_streams_end() {
        let mut stream: &[u8] = b"\x02\0\0\0{}\x04\0\0\0true\x09\0\0\0cut";
        assert_eq!(read_message(&mut stream).unwrap(), b"{}");
        assert_eq!(read_message(&mut stream).unwrap(), b"true");
        assert!(read_message(&mut stream).is_none());
        let mut huge: &[u8] = b"\xff\xff\xff\x7f....";
        assert!(read_message(&mut huge).is_none());
    }
}

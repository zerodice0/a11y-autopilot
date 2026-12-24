use std::io;
use std::mem::size_of;
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};

use x11rb::errors::ConnectError;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb_protocol::parse_display::{parse_display, ParsedDisplay};
use x11rb_protocol::xauth::get_auth;

pub fn connect() -> Result<(RustConnection, usize), ConnectError> {
    let name = std::env::var("DISPLAY").ok();
    let display = match name.as_deref() {
        Some(name) => parse(name)?,
        None => parse_display(None)?,
    };
    let (stream, (family, address)) = if is_local(&display) {
        let path;
        let path = if display.host.starts_with('/') {
            &display.host
        } else {
            path = format!("/tmp/.X11-unix/X{}", display.display);
            &path
        };
        DefaultStream::from_unix_stream(local_socket(path)?)?
    } else {
        let port = 6000_u16.checked_add(display.display).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "X11 display number exceeds the TCP port range",
            )
        })?;
        // An explicit hostname, including localhost for SSH forwarding, uses TCP.
        DefaultStream::from_tcp_stream(TcpStream::connect((display.host.as_str(), port))?)?
    };
    let (auth_name, auth_data) = get_auth(family, &address, display.display)
        .unwrap_or(None)
        .unwrap_or_default();
    let screen = usize::from(display.screen);
    let connection =
        RustConnection::connect_to_stream_with_auth_info(stream, screen, auth_name, auth_data)?;
    Ok((connection, screen))
}

fn parse(name: &str) -> Result<ParsedDisplay, ConnectError> {
    // x11rb treats `unix:` as a pathname prefix. Xlib also accepts `unix:N`.
    let name = if name.strip_prefix("unix:").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    }) {
        &name[4..]
    } else {
        name
    };
    Ok(parse_display(Some(name))?)
}

fn is_local(display: &ParsedDisplay) -> bool {
    display.host.is_empty()
        || display.host == "unix"
        || matches!(display.protocol.as_deref(), Some("unix" | "local"))
}

fn local_socket(path: &str) -> io::Result<UnixStream> {
    // Xorg listens at both addresses. Another server can unlink the filesystem
    // name, but cannot change which process is bound to the abstract address.
    let socket = SocketAddr::from_abstract_name(path)
        .and_then(|address| UnixStream::connect_addr(&address))
        .or_else(|_| UnixStream::connect(path))?;
    // Either socket can be created by a different uid. Do not send it our cookie.
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if status == -1 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>()
        || (cred.uid != 0 && cred.uid != unsafe { libc::geteuid() })
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "X11 socket owner is not the current user or root",
        ));
    }
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn distinguishes_local_displays_from_ssh_forwarding() {
        for name in [":21.3", "unix:21.3", "unix/:21.3", "local/:21.3"] {
            let display = parse(name).unwrap();
            assert!(is_local(&display), "{name}");
            assert_eq!((display.display, display.screen), (21, 3));
        }
        for name in ["localhost:21", "[::1]:21", "example.invalid:21"] {
            assert!(!is_local(&parse(name).unwrap()), "{name}");
        }
    }

    #[test]
    fn abstract_socket_connects_without_a_filesystem_entry() {
        let path = format!("/a11y-autopilot-test/{}", std::process::id());
        let address = SocketAddr::from_abstract_name(path.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        let client = local_socket(&path).unwrap();
        let (peer, _) = listener.accept().unwrap();
        (&client).write_all(b"X").unwrap();
        let mut byte = [0];
        (&peer).read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"X");
    }

    #[test]
    fn falls_back_to_the_filesystem_socket_if_no_abstract_listener_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("X");
        let listener = UnixListener::bind(&path).unwrap();
        let client = local_socket(path.to_str().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        (&client).write_all(b"X").unwrap();
        let mut byte = [0];
        (&peer).read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"X");
    }
}

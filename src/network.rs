//! Attaching a VM to the switches of its networks (krun-net).

use std::io::{self, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::protocol::{Network, NetworkReply};

/// Asks the switch of a network for the socket of a VM. The VM stays on the
/// network while the returned stream is open.
pub fn attach(network: &Network) -> io::Result<(UnixStream, OwnedFd)> {
    let mut stream = connect(Path::new(&network.socket))?;
    let mut request = serde_json::to_vec(&network.request).map_err(io::Error::other)?;
    request.push(b'\n');
    stream.write_all(&request)?;

    let (reply, fd) = recv_with_fd(&stream)?;
    let reply: NetworkReply =
        serde_json::from_slice(reply.trim_ascii()).map_err(io::Error::other)?;
    if !reply.error.is_empty() {
        return Err(io::Error::other(reply.error));
    }
    let fd = fd.ok_or_else(|| io::Error::other("the switch sent no socket"))?;
    Ok((stream, fd))
}

/// Connects to a socket whose path may be too long for an address: from its
/// directory. The monitor has one thread, so changing directory is safe.
fn connect(path: &Path) -> io::Result<UnixStream> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return UnixStream::connect(path);
    };
    let cwd = std::env::current_dir()?;
    std::env::set_current_dir(dir)?;
    let stream = UnixStream::connect(name);
    std::env::set_current_dir(cwd)?;
    stream
}

/// Receives one message, and the descriptor that comes with it if any.
fn recv_with_fd(stream: &UnixStream) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    use std::os::fd::AsRawFd;

    let mut data = vec![0u8; 4096];
    // Room for one descriptor, aligned as cmsghdr needs.
    let mut control = [0u64; 8];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    // SAFETY: msg points to buffers that live for the call.
    let (n, fd) = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as libc::socklen_t;
        let n = libc::recvmsg(stream.as_raw_fd(), &mut msg, 0);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fd = None;
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let raw = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>());
                let owned = OwnedFd::from_raw_fd(raw);
                crate::util::set_cloexec(raw)?;
                fd = Some(owned);
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
        (n as usize, fd)
    };
    data.truncate(n);
    Ok((data, fd))
}

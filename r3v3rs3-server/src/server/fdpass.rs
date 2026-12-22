//! Passes file descriptors between processes over a Unix stream socket.
//!
//! The stable standard library has no ancillary data API, so this module calls `sendmsg` and
//! `recvmsg` through `libc` and builds one `SCM_RIGHTS` control message itself.

use libc::{
    CMSG_DATA, CMSG_FIRSTHDR, CMSG_LEN, CMSG_NXTHDR, SCM_RIGHTS, SOL_SOCKET, iovec, msghdr,
    recvmsg, sendmsg,
};
use std::io::Result;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr;

/// The Linux flag for `recvmsg` to set `FD_CLOEXEC` on received file descriptors atomically.
const MSG_CMSG_CLOEXEC: libc::c_int = 0x4000_0000;

/// The most descriptors that Linux takes in one message (`SCM_MAX_FD`).
const MAX_FDS_PER_MESSAGE: usize = 253;

/// The data byte of the last message. A list that fits one message looks the same as in the
/// releases that always sent one message, so an upgrade between them works in both directions.
const LAST_MESSAGE: u8 = 1;

/// The data byte of a message that another message with more descriptors follows.
const MORE_MESSAGES: u8 = 2;

/// The byte length of the data that one control message with `fds` carries.
fn cmsg_data_len(fds: &[RawFd]) -> usize {
    std::mem::size_of_val(fds)
}

/// A zeroed buffer for one control message with `data_len` bytes of data, and its length in bytes.
/// The buffer consists of `u64` values, because the headers in it need their alignment.
fn control_buffer(data_len: usize) -> (Vec<u64>, usize) {
    // SAFETY: CMSG_SPACE only computes a size.
    let len = unsafe { libc::CMSG_SPACE(data_len as _) } as usize;
    (vec![0; len.div_ceil(std::mem::size_of::<u64>())], len)
}

/// Sends the duplicates of the descriptors to the other end of `stream`, in as many messages
/// as they need.
pub fn send_fds(stream: &UnixStream, fds: &[RawFd]) -> Result<()> {
    let mut rest = fds;
    while rest.len() > MAX_FDS_PER_MESSAGE {
        let (message, next) = rest.split_at(MAX_FDS_PER_MESSAGE);
        send_message(stream, MORE_MESSAGES, message)?;
        rest = next;
    }
    send_message(stream, LAST_MESSAGE, rest)
}

/// Sends one message with its marker byte and the duplicates of the descriptors.
fn send_message(stream: &UnixStream, marker: u8, fds: &[RawFd]) -> Result<()> {
    let data = [marker];
    let mut io = iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    let (mut control, control_len) = control_buffer(cmsg_data_len(fds));
    // A struct literal would not compile on musl, where msghdr has extra padding fields.
    // SAFETY: an all-zero msghdr is valid, with null pointers and zero lengths.
    let mut message: msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut io;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    message.msg_controllen = control_len as _;
    // SAFETY: `control` is aligned for a header and holds one header with the bytes of `fds`.
    // `message` points to `io`, `data` and `control`, which live until sendmsg returns.
    unsafe {
        let header = message.msg_control as *mut libc::cmsghdr;
        (*header).cmsg_level = SOL_SOCKET;
        (*header).cmsg_type = SCM_RIGHTS;
        (*header).cmsg_len = CMSG_LEN(cmsg_data_len(fds) as _) as _;
        ptr::copy_nonoverlapping(fds.as_ptr(), CMSG_DATA(header) as *mut RawFd, fds.len());
        if sendmsg(stream.as_raw_fd(), &message, 0) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Receives the descriptors that one `send_fds` of the other end of `stream` sent. The read must
/// start at the beginning of one message, because a read that starts inside an earlier message
/// drops its ancillary data.
pub fn recv_fds(stream: &UnixStream) -> Result<Vec<OwnedFd>> {
    let mut fds = Vec::new();
    loop {
        let (marker, received) = recv_message(stream)?;
        fds.extend(received);
        if marker != MORE_MESSAGES {
            return Ok(fds);
        }
    }
}

/// Receives one message: its marker byte and its descriptors.
fn recv_message(stream: &UnixStream) -> Result<(u8, Vec<OwnedFd>)> {
    // The message carries one marker byte. A larger buffer reads into the frame that follows on
    // a system that joins stream messages, such as macOS, and that frame loses its first bytes.
    let mut data = [0u8; 1];
    let mut io = iovec {
        iov_base: data.as_mut_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    };
    let (mut control, control_len) =
        control_buffer(std::mem::size_of::<[RawFd; MAX_FDS_PER_MESSAGE]>());
    // A struct literal would not compile on musl, where msghdr has extra padding fields.
    // SAFETY: an all-zero msghdr is valid, with null pointers and zero lengths.
    let mut message: msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut io;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    message.msg_controllen = control_len as _;
    // SAFETY: `message` points to `io`, `data` and `control`, which outlive this block, and
    // `control` is aligned for the headers. The kernel writes whole headers with their data and
    // sets msg_controllen to the written length, which the CMSG macros respect. Each received
    // descriptor is new in this process, so the OwnedFd is its only owner.
    unsafe {
        match recvmsg(stream.as_raw_fd(), &mut message, MSG_CMSG_CLOEXEC) {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            read if read < 0 => return Err(std::io::Error::last_os_error()),
            _ => {}
        }
        let mut header = CMSG_FIRSTHDR(&message);
        while let Some(current) = header.as_ref() {
            if current.cmsg_level == SOL_SOCKET && current.cmsg_type == SCM_RIGHTS {
                let data_len = (current.cmsg_len as u64).saturating_sub(CMSG_LEN(0 as _) as u64);
                let received = data_len as usize / std::mem::size_of::<RawFd>();
                let source = CMSG_DATA(current) as *const RawFd;
                let fds = (0..received)
                    .map(|index| {
                        let fd = ptr::read(source.add(index));
                        if fd < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                        Ok(OwnedFd::from_raw_fd(fd))
                    })
                    .collect::<Result<_>>()?;
                return Ok((data[0], fds));
            }
            header = CMSG_NXTHDR(&message, current);
        }
    }
    // Linux leaves the control message of an empty list out.
    Ok((data[0], Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn a_passed_listener_fd_accepts_a_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (sender, receiver) = UnixStream::pair().unwrap();

        send_fds(&sender, &[listener.as_raw_fd()]).unwrap();
        std::mem::drop(listener);
        let mut passed = recv_fds(&receiver).unwrap();
        assert_eq!(passed.len(), 1);
        let inherited = TcpListener::from(passed.remove(0));

        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let (mut conn, _) = inherited.accept().unwrap();
        client.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        conn.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
    }

    /// A handover passes every listener of the server, but Linux takes at most 253 descriptors in
    /// one message (`SCM_MAX_FD`). All of them must arrive in the order in which they were sent,
    /// because the receiver pairs them with their addresses.
    #[test]
    fn more_descriptors_than_one_message_takes_arrive_in_order() {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let second = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut fds = vec![first.as_raw_fd(); 253];
        fds.extend([second.as_raw_fd(); 253]);
        fds.push(first.as_raw_fd());
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();

        send_fds(&sender, &fds).unwrap();
        sender.write_all(b"the next frame").unwrap();
        let addrs = recv_fds(&receiver)
            .unwrap()
            .into_iter()
            .map(|fd| TcpListener::from(fd).local_addr().unwrap())
            .collect::<Vec<_>>();

        let mut expected = vec![first.local_addr().unwrap(); 253];
        expected.extend([second.local_addr().unwrap(); 253]);
        expected.push(first.local_addr().unwrap());
        assert_eq!(addrs, expected);
        let mut rest = [0u8; 14];
        receiver.read_exact(&mut rest).unwrap();
        assert_eq!(&rest, b"the next frame");
    }

    #[test]
    fn the_bytes_after_the_descriptors_stay_in_the_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        send_fds(&sender, &[listener.as_raw_fd()]).unwrap();
        sender.write_all(b"the next frame").unwrap();
        assert_eq!(recv_fds(&receiver).unwrap().len(), 1);
        let mut rest = [0u8; 14];
        receiver.read_exact(&mut rest).unwrap();
        assert_eq!(&rest, b"the next frame");
    }

    /// A server without a port and without a WebUI listener has an empty list to hand over. An
    /// error here would end the new process after the old one counted the handover as done.
    #[test]
    fn an_empty_list_arrives_as_an_empty_list() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        send_fds(&sender, &[]).unwrap();
        assert!(recv_fds(&receiver).unwrap().is_empty());
    }

    #[test]
    fn an_end_of_stream_without_descriptors_is_an_error() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        std::mem::drop(sender);
        assert!(recv_fds(&receiver).is_err());
    }

    #[test]
    fn received_descriptors_have_cloexec_set() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (sender, receiver) = UnixStream::pair().unwrap();
        send_fds(&sender, &[listener.as_raw_fd()]).unwrap();
        let passed = recv_fds(&receiver).unwrap();
        assert_eq!(passed.len(), 1);
        // SAFETY: F_GETFD reads the flags of an open descriptor and touches no memory.
        let flags = unsafe { libc::fcntl(passed[0].as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }
}

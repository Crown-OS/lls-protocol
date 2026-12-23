use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::time::Duration;

use socket2::Socket;

use super::Connection;

pub(super) fn wake(socket: &UnixDatagram) {
    // A full nonblocking socket already has a wakeup pending.
    let _ = socket.send(&[1]);
}

pub(super) fn wait(
    socket: &UnixDatagram,
    backup: Option<&UnixDatagram>,
    connections: &[Connection<Socket>],
    delay: Duration,
) -> io::Result<()> {
    let mut watched = [libc::pollfd {
        fd: -1,
        events: libc::POLLIN,
        revents: 0,
    }; 14];
    let Some((commands, lanes)) = watched.split_first_mut() else {
        return Ok(());
    };
    commands.fd = socket.as_raw_fd();
    let Some((control, lanes)) = lanes.split_first_mut() else {
        return Ok(());
    };
    control.fd = backup.map_or(-1, AsRawFd::as_raw_fd);
    for (watch, connection) in lanes.iter_mut().zip(connections) {
        watch.fd = connection.descriptor();
        if connection.wants_write() {
            watch.events |= libc::POLLOUT;
        }
    }
    let timeout = i32::try_from(delay.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
    let count = libc::nfds_t::try_from(watched.len()).map_err(io::Error::other)?;
    // SAFETY: the descriptor array and its socket owners stay alive for this poll.
    if unsafe { libc::poll(watched.as_mut_ptr(), count, timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    while socket.recv(&mut [0]).is_ok() {}
    Ok(())
}

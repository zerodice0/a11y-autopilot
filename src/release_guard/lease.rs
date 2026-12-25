//! The X11 helper keeps the current flock's open file description, not the
//! lock file itself. Transfer a new descriptor for each input lease and close
//! it after releasing the journal so the helper can stay alive between plans.

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::sync::Mutex;

use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
};

use super::{json, Helper, Scope, Value, CHILD_FD};

static HELPER: Mutex<Option<Helper>> = Mutex::new(None);

pub(super) fn prepare(scope: &mut Scope) -> io::Result<()> {
    if scope.attached {
        return Ok(());
    }
    let mut slot = HELPER.lock().unwrap();
    if slot.is_none() {
        *slot = Some(Helper::spawn()?);
    }
    // SAFETY: the plan's LockGuard outlives the release scope.
    let fd = unsafe { BorrowedFd::borrow_raw(scope.fd) };
    let helper = slot.as_mut().expect("started release helper");
    let result = transfer(&helper.leases, fd).and_then(|()| helper.send(json!({"lease": true})));
    if result.is_err() {
        *slot = None;
    }
    scope.attached = result.is_ok();
    result
}

pub(super) fn send(payload: Value) -> io::Result<()> {
    let mut slot = HELPER.lock().unwrap();
    let helper = slot.as_mut().ok_or_else(|| io::Error::other("the X11 release helper disconnected"))?;
    let result = helper.send(payload);
    if result.is_err() {
        // A caller may still hold GrabServer. Signal EOF now, but only wait
        // for the child after it is safe to replay input on its own connection.
        helper.send.take();
    }
    result
}

pub(super) fn finish() {
    // The parent still owns the lock. Either the helper acknowledges draining
    // the journal, or dropping the pipe waits for its EOF cleanup.
    let mut slot = HELPER.lock().unwrap();
    if slot.as_mut().is_some_and(|helper| helper.send(json!({"finish": true})).is_err()) {
        *slot = None;
    }
}

fn transfer(socket: &UnixDatagram, fd: BorrowedFd<'_>) -> io::Result<()> {
    let mut bytes = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut bytes);
    let rights = [fd];
    if !control.push(SendAncillaryMessage::ScmRights(&rights)) {
        return Err(io::Error::other("the X11 lease control message did not fit"));
    }
    sendmsg(socket, &[IoSlice::new(&[0])], &mut control, SendFlags::DONTWAIT)?;
    Ok(())
}

pub(super) fn receiver() -> impl FnMut(bool) -> io::Result<()> {
    // SAFETY: the helper inherits its end of the dedicated socket on CHILD_FD.
    let socket = unsafe { UnixDatagram::from_raw_fd(CHILD_FD) };
    let mut lease: Option<OwnedFd> = None;
    move |begin| {
        if !begin {
            drop(lease.take());
            return Ok(());
        }
        let mut bytes = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut bytes);
        recvmsg(
            &socket,
            &mut [IoSliceMut::new(&mut [0])],
            &mut control,
            RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
        )?;
        lease = control.drain().find_map(|message| match message {
            RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
            _ => None,
        });
        if lease.is_none() {
            return Err(io::Error::other("the X11 release helper did not receive an input lease"));
        }
        Ok(())
    }
}

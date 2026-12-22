//! The network layer, **as a loadable module reaches it**: a device by name,
//! a UDP port to listen on, frames to build and transmit.
//!
//! A module is linked on its own, so the C ABI is the only seam it shares
//! with the layer, and these are its wrappers. Nothing inside the kernel
//! image comes through here: a NIC's driver registers with the `net` crate
//! as a `net::NetDriver` and moves `net::Frame`s, and the layer's own
//! services hold a `net::Nic`. What is at the bottom -- the kernel's
//! command-line parameters and its log -- is C++'s, and the layer asks for
//! it here like any other kernel service.
//!
//! A module that serves a UDP port implements [`UdpHandler`] and hands it to
//! [`Nic::listen`]: frames arrive as a [`Lent`], the end of a receive batch
//! is told, and what only the receive path touches -- the replies a batch
//! gathers, a [`TxBatch`] -- sits in an [`RxOwned`], reached with the
//! [`RxContext`] each call is lent. No pointer is cast and no lock is taken
//! on the way, which is the point: this is the path a load test measures.

use alloc::sync::Arc;
use core::marker::PhantomData;

use ffi::net;

pub use ffi::net::RxStats;

/// A network device already in the kernel's table -- `eth0` -- for a service
/// that sends and receives over it rather than drives it. Devices live as
/// long as the kernel does, so a Nic holds nothing and copies freely.
#[derive(Clone, Copy)]
pub struct Nic {
    handle: usize,
}

/// Why a UDP listener was refused
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenError {
    /// Someone has the port already -- the UDP shell, DHCP, another server.
    PortTaken,
    /// The device's listener table is full.
    TableFull,
    /// Port 0.
    Invalid,
}

impl ListenError {
    /// What `kernel_net_udp_listen` answered, when it was not 0.
    fn of(code: i32) -> Self {
        match code {
            net::NET_LISTEN_PORT_TAKEN => ListenError::PortTaken,
            net::NET_LISTEN_TABLE_FULL => ListenError::TableFull,
            _ => ListenError::Invalid,
        }
    }
}

/// What a module's UDP listener hands datagrams to. `Send + Sync`, because
/// the receive pass runs on whichever CPU the soft IRQ does while a task of
/// the module's reads the same handler's counters.
pub trait UdpHandler: Send + Sync + 'static {
    /// One datagram's frame, lent for the length of the call.
    fn on_frame(&self, frame: Lent<'_>, rx: &mut RxContext);

    /// The end of a receive batch, whether or not it had anything for this
    /// port: the moment to hand the NIC what was built.
    fn on_batch_end(&self, _rx: &mut RxContext) {}
}

/// A frame the receive path lends a listener for the length of one call.
pub struct Lent<'a> {
    handle: usize,
    _for_the_call: PhantomData<&'a [u8]>,
}

impl Lent<'_> {
    /// The frame's bytes, Ethernet header first.
    #[inline]
    pub fn bytes(&self) -> &[u8] {
        /* The receive path holds the frame for the whole call, which
         * outlives this borrow, and does not write it meanwhile. */
        unsafe { NetFrame::lent(self.handle) }
    }

    /// The frame, to keep past the call -- to answer in, where it lies. The
    /// receive path's own reference is then not the last, and it never looks
    /// at the bytes again.
    #[inline]
    pub fn retain(self) -> NetFrame {
        unsafe { NetFrame::retain(self.handle) }
    }
}

/// Receive lanes run concurrently on their own soft IRQ types. A listener's
/// calls on one lane are serial, and this context identifies the lane whose
/// state they may touch. Only the two functions the kernel calls a typed
/// listener through make one.
pub struct RxContext {
    lane: usize,
}

/// What one receive lane touches: a driver's receive ring, or the replies a
/// listener gathers during a batch. Each lane has its own value, reached
/// without a lock through the [`RxContext`] lent to that lane.
pub const RX_LANES: usize = 4;

pub struct RxOwned<T>([core::cell::UnsafeCell<T>; RX_LANES]);

/* Different cells may run on different CPUs at once, never the same cell. */
unsafe impl<T: Send> Sync for RxOwned<T> {}

impl<T> RxOwned<T> {
    pub fn from_fn(mut make: impl FnMut() -> T) -> Self {
        Self(core::array::from_fn(|_| core::cell::UnsafeCell::new(make())))
    }

    #[inline]
    pub fn get<'a>(&'a self, rx: &'a mut RxContext) -> &'a mut T {
        /* The lane's soft IRQ is serial, and the borrow lasts no longer than
         * the context from which it was made. */
        unsafe { &mut *self.0[rx.lane].get() }
    }
}

pub fn selftest() -> bool {
    let owned = RxOwned::from_fn(|| 0usize);
    for lane in 0..RX_LANES {
        let mut rx = RxContext { lane };
        *owned.get(&mut rx) = lane + 11;
    }
    for lane in 0..RX_LANES {
        let mut rx = RxContext { lane };
        if *owned.get(&mut rx) != lane + 11 {
            return false;
        }
    }
    for index in 0..MAX_DEVICES {
        let mut name = [0u8; 5];
        name[..3].copy_from_slice(b"eth");
        let len = if index < 10 {
            name[3] = b'0' + index as u8;
            4
        } else {
            name[3] = b'1';
            name[4] = b'0' + (index - 10) as u8;
            5
        };
        let Ok(name) = core::str::from_utf8(&name[..len]) else { continue };
        let Some(nic) = Nic::find(name) else { continue };
        if nic.ip() != 0 && Nic::with_ip(nic.ip()).map(|found| found.handle()) != Some(nic.handle()) {
            return false;
        }
    }
    Nic::with_ip(0).is_none() && Nic::with_ip(u32::MAX).is_none()
}

/* What the kernel calls a typed listener through. `ctx` is the hold
 * `Nic::listen` took on the handler, which the listener's drop gives up only
 * after `kernel_net_udp_unlisten` has waited out every call of these. */

extern "C" fn on_frame<H: UdpHandler>(ctx: *mut u8, frame: usize, lane: usize) {
    let handler = unsafe { &*(ctx as *const H) };
    let mut rx = RxContext { lane };
    let bytes = if crate::trace::on::<crate::trace::VnetIo>() {
        unsafe { net::kernel_netframe_len(frame) }
    } else {
        0
    };
    let _span = crate::trace::VnetIoSpan::new(crate::trace::VnetIoStage::NicRx, 0,
        u32::try_from(bytes).unwrap_or(u32::MAX), 1, u16::try_from(lane).unwrap_or(u16::MAX), 0);
    handler.on_frame(Lent { handle: frame, _for_the_call: PhantomData }, &mut rx);
}

extern "C" fn on_batch_end<H: UdpHandler>(ctx: *mut u8, lane: usize) {
    let handler = unsafe { &*(ctx as *const H) };
    let mut rx = RxContext { lane };
    handler.on_batch_end(&mut rx);
}

/// # Safety
/// `ctx` is an `Arc<H>` turned into a word by `Nic::listen`, given up once.
unsafe fn release<H>(ctx: usize) {
    drop(unsafe { Arc::from_raw(ctx as *const H) });
}

/// The most network devices the kernel keeps.
pub const MAX_DEVICES: usize = 16;

impl Nic {
    pub fn find(name: &str) -> Option<Self> {
        let handle = unsafe { net::kernel_net_find(name.as_ptr(), name.len()) };
        if handle == 0 { None } else { Some(Self { handle }) }
    }

    /// The device whose own address is `ip`, if one is configured.
    pub fn with_ip(ip: u32) -> Option<Self> {
        if ip == 0 {
            return None;
        }
        for index in 0..MAX_DEVICES {
            let mut name = [0u8; 5];
            name[..3].copy_from_slice(b"eth");
            let len = if index < 10 {
                name[3] = b'0' + index as u8;
                4
            } else {
                name[3] = b'1';
                name[4] = b'0' + (index - 10) as u8;
                5
            };
            let Ok(name) = core::str::from_utf8(&name[..len]) else { continue };
            let Some(nic) = Self::find(name) else { continue };
            if nic.ip() == ip {
                return Some(nic);
            }
        }
        None
    }

    /// The device a handle names: what a call arriving from outside
    /// carries, `kernel_net_find`'s answer passed on. Any word will do: the
    /// device table looks up every handle it is given, and one it never gave
    /// out names no device -- whatever is asked of it answers nothing.
    pub fn from_handle(handle: usize) -> Option<Self> {
        if handle == 0 { None } else { Some(Self { handle }) }
    }

    /// Its address, host byte order; 0 until it has one.
    #[inline]
    pub fn ip(&self) -> u32 {
        net::kernel_net_ip(self.handle)
    }

    pub fn mac(&self) -> [u8; 6] {
        let mut mac = [0u8; 6];
        unsafe { net::kernel_net_mac(self.handle, mac.as_mut_ptr()) };
        mac
    }

    /// The device, for the wrappers of other kernel calls that take one
    /// (`tcp::TcpListener::bind`).
    pub(crate) fn handle(&self) -> usize {
        self.handle
    }

    /// Whether `other` is this same device.
    #[inline]
    pub fn is(&self, other: &Nic) -> bool {
        self.handle == other.handle
    }

    /// Every UDP datagram to `port`, handed to `handler` from the receive
    /// softirq, and the end of every receive batch with it. Refused for a
    /// port someone else has. The listener holds the handler for as long as
    /// it lives, and goes -- with its hold -- when the returned handle is
    /// dropped, once any call still running has returned.
    ///
    /// The handler runs on the receive path of every packet the machine
    /// gets: nothing that sleeps, and nothing long.
    pub fn listen<H: UdpHandler>(
        &self, port: u16, handler: Arc<H>,
    ) -> core::result::Result<UdpListener, ListenError> {
        /* The listener's own hold on the handler, as the word the kernel
         * hands back to the two functions below. `release` is what gives it
         * up: here, if the kernel takes no listener, or in the drop. */
        let ctx = Arc::into_raw(handler) as *mut u8;

        let code = unsafe {
            net::kernel_net_udp_listen(
                self.handle, port, on_frame::<H>, Some(on_batch_end::<H>), ctx)
        };
        if code != 0 {
            unsafe { release::<H>(ctx as usize) };
            return Err(ListenError::of(code));
        }
        Ok(UdpListener { nic: *self, port, ctx: ctx as usize, release: release::<H> })
    }

    /// How many more frames the transmit queue has room for right now.
    /// `transmit` and `TxBatch::send` release what finds no room; a sender
    /// that asks first, and builds no more than the answer, loses nothing
    /// that way while it is the only one sending.
    #[inline]
    pub fn tx_room(&self) -> usize {
        net::kernel_net_tx_room(self.handle)
    }

    /// Where a frame to `ip` (host byte order) goes on the wire: the address
    /// itself on this device's subnet, the gateway off it, as ARP answers.
    /// What a sender that builds its own frames asks once, before the first.
    /// Task context: a cache miss sends a request and sleeps for the answer,
    /// up to three seconds. None when nothing answered.
    pub fn resolve(&self, ip: u32) -> Option<[u8; 6]> {
        let answer = net::kernel_net_resolve(self.handle, ip);
        if answer.found != 0 { Some(answer.mac) } else { None }
    }

    /// Queues a frame to transmit; false when the queue had no room and it
    /// was dropped.
    #[inline]
    pub fn transmit(&self, frame: NetFrame) -> bool {
        let handle = frame.into_raw();
        unsafe { net::kernel_net_submit_tx(self.handle, &handle, 1) == 1 }
    }

    /// Queues a run of frames -- one lock and one doorbell for the lot --
    /// from any context. Takes every one; returns how many were queued, the
    /// rest dropped. `TxBatch::send` is how anything outside this file
    /// reaches it.
    ///
    /// # Safety
    /// Each is a frame handle the caller owns (`NetFrame::into_raw`) and
    /// gives up here.
    #[inline]
    unsafe fn transmit_raw(&self, frames: &[usize]) -> usize {
        if frames.is_empty() {
            return 0;
        }
        unsafe { net::kernel_net_submit_tx(self.handle, frames.as_ptr(), frames.len()) }
    }

    /// The same, with frames past `taken` left to the caller.
    ///
    /// # Safety
    /// Each is a frame handle the caller owns. Only the taken prefix is
    /// given up here.
    #[inline]
    unsafe fn transmit_some_raw(&self, frames: &[usize]) -> net::TxSome {
        if frames.is_empty() {
            return net::TxSome { taken: 0, queued: 0 };
        }
        unsafe { net::kernel_net_submit_tx_some(self.handle, frames.as_ptr(), frames.len()) }
    }
}

/// Why NAT would not go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NatError {
    /// No device has a gateway to go out through: no lease yet, or none of
    /// them routes anywhere.
    NoUplink,
    /// This device will not do: it has no address, or names none.
    Device,
    /// It is on already: there is one at a time.
    Busy,
    NoMemory,
}

/// NAT from a device out through the machine's default route, for as long
/// as this lives: `Nic::nat`.
pub struct Nat {
    inner: usize,
    outer: Nic,
}

impl Nic {
    /// NAT on: what is behind this device -- a virtual NIC's guests --
    /// reaches the world through the device the default route is on, from
    /// that device's address, until the returned value is dropped. One at a
    /// time in the whole kernel. Task context: it allocates its table.
    pub fn nat(&self) -> core::result::Result<Nat, NatError> {
        let on = net::kernel_net_nat_enable(crate::owner::here(), self.handle);
        match on.code {
            net::NAT_ON => Ok(Nat { inner: self.handle, outer: Nic { handle: on.outer } }),
            net::NAT_NO_UPLINK => Err(NatError::NoUplink),
            net::NAT_BUSY => Err(NatError::Busy),
            net::NAT_NO_MEMORY => Err(NatError::NoMemory),
            _ => Err(NatError::Device),
        }
    }
}

impl Nat {
    /// The device it goes out through.
    pub fn outer(&self) -> Nic {
        self.outer
    }

    /// Every mapping of the guest at `ip` (host byte order) forgotten: its
    /// guest has gone, and its address goes to the next one. How many there
    /// were.
    pub fn forget(&self, ip: u32) -> usize {
        net::kernel_net_nat_forget(self.inner, ip) as usize
    }

    /// The public address `public` mapped one to one to the guest at
    /// `inner_ip`, at `mac`, which takes packets of `mtu` bytes at most: the
    /// world reaches the guest at it, and the guest goes out from it, until
    /// the returned value is dropped -- or NAT goes off.
    pub fn map(&self, public: u32, inner_ip: u32, mac: [u8; 6], mtu: u16) -> core::result::Result<OneToOne, MapError> {
        let word = u64::from_be_bytes([0, 0, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]]);
        let rule = net::kernel_net_nat_map(self.inner, public, inner_ip, word, u32::from(mtu));
        match rule.code {
            net::NAT_MAPPED => Ok(OneToOne { inner: self.inner, public, id: rule.id }),
            code => Err(MapError::of(code)),
        }
    }

    /// The network `net`/`mask` behind the inner device besides its own
    /// subnet, its gateway `gw` on it: masqueraded as the subnet is, until
    /// the returned value is dropped -- or NAT goes off.
    pub fn inside(&self, net: u32, mask: u32, gw: u32) -> core::result::Result<Inside, MapError> {
        let rule = net::kernel_net_nat_inside(self.inner, net, mask, gw);
        match rule.code {
            net::NAT_MAPPED => Ok(Inside { inner: self.inner, id: rule.id }),
            code => Err(MapError::of(code)),
        }
    }
}

impl Drop for Nat {
    fn drop(&mut self) {
        net::kernel_net_nat_disable(self.inner);
    }
}

/// Why a public address was not mapped, or a network not put behind the
/// inner device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// NAT is not on for it.
    Off,
    /// The address, or the guest's, mapped already; a network overlapping
    /// one there is.
    Taken,
    /// An address that will not do: this machine's own, none a host may
    /// have, a guest's behind none of the inner device's networks.
    Bad,
    /// As many as there may be already.
    Full,
}

impl MapError {
    fn of(code: i32) -> MapError {
        match code {
            net::NAT_MAP_OFF => MapError::Off,
            net::NAT_MAP_TAKEN => MapError::Taken,
            net::NAT_MAP_FULL => MapError::Full,
            _ => MapError::Bad,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            MapError::Off => "NAT is off",
            MapError::Taken => "the address is mapped already",
            MapError::Bad => "not an address that may be mapped",
            MapError::Full => "as many are mapped as may be",
        }
    }
}

/// A public address mapped one to one (`Nat::map`): mapped no longer when
/// dropped.
pub struct OneToOne {
    inner: usize,
    id: u64,
    public: u32,
}

impl OneToOne {
    pub fn public(&self) -> u32 {
        self.public
    }
}

impl Drop for OneToOne {
    fn drop(&mut self) {
        net::kernel_net_nat_unmap(self.inner, self.id);
    }
}

/// A network behind the inner device (`Nat::inside`): behind it no longer
/// when dropped.
pub struct Inside {
    inner: usize,
    id: u64,
}

impl Drop for Inside {
    fn drop(&mut self) {
        net::kernel_net_nat_outside(self.inner, self.id);
    }
}

/// A UDP port listened on, from `Nic::listen`; given back on drop, once
/// no call of its callback is still running -- so what the callback reaches
/// may go right after. Task context: the drop may wait.
pub struct UdpListener {
    nic: Nic,
    port: u16,
    /* what it was registered with, which is what takes away this listener
       and nobody else's on the port */
    ctx: usize,
    /* what gives up the listener's hold on its handler: last of all */
    release: unsafe fn(usize),
}

/* A handle -- a device, a port and the word it was registered with -- and
 * the kernel's listener table is what it names. */
unsafe impl Send for UdpListener {}

impl Drop for UdpListener {
    fn drop(&mut self) {
        net::kernel_net_udp_unlisten(self.nic.handle, self.port, self.ctx as *mut u8);
        /* No call is running and none will start: the handler may go. */
        unsafe { (self.release)(self.ctx) };
    }
}

/// Frames gathered to go to the NIC together -- at most `N`, with one lock
/// and one doorbell for the lot: the replies a listener builds during a
/// receive batch, or what a sender has made since it last handed over.
pub struct TxBatch<const N: usize> {
    /* each a frame reference this holds, as the word the kernel takes */
    frames: [usize; N],
    len: usize,
}

impl<const N: usize> TxBatch<N> {
    pub const fn new() -> Self {
        Self { frames: [0; N], len: 0 }
    }

    /// Initialize an already allocated batch without making an array on the
    /// stack, for a large batch built in place on the heap. All zeroes are a
    /// valid batch: no frame handles and length zero.
    ///
    /// # Safety
    /// `ptr` is valid for writes and aligned, and no initialized batch exists
    /// at that address yet.
    pub unsafe fn init(ptr: *mut Self) {
        unsafe { ptr.write_bytes(0, 1) }
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.len >= N
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Takes the frame. False, and the frame released, when there is no room.
    #[inline]
    pub fn push(&mut self, frame: NetFrame) -> bool {
        if self.is_full() {
            return false;
        }
        self.frames[self.len] = frame.into_raw();
        self.len += 1;
        true
    }

    /// Everything gathered, released unsent.
    pub fn clear(&mut self) {
        for &handle in &self.frames[..self.len] {
            drop(unsafe { NetFrame::from_raw(handle) });
        }
        self.len = 0;
    }

    /// Everything gathered, to the device: how many it queued. The rest it
    /// releases, and the batch is empty either way.
    #[inline]
    pub fn send(&mut self, nic: &Nic) -> usize {
        /* Each is a reference `push` took over, given up here. */
        let queued = unsafe { nic.transmit_raw(&self.frames[..self.len]) };
        self.len = 0;
        queued
    }

    /// `send`, timed as the physical transmit stage of `vnet_io`: one record
    /// for the whole batch, of its bytes and frames.
    #[inline]
    pub fn send_with_id(&mut self, nic: &Nic, id: u64, bytes: u32) -> usize {
        if self.is_empty() {
            return 0;
        }
        let _span = crate::trace::VnetIoSpan::new(crate::trace::VnetIoStage::NicTx, id, bytes,
            u16::try_from(self.len).unwrap_or(u16::MAX), 0, 0);
        self.send(nic)
    }

    /// As many as the device takes. Returns `(taken, queued)`: malformed
    /// frames are taken and refused, while what found no room stays here in
    /// order for the caller to offer again.
    #[inline]
    pub fn send_some(&mut self, nic: &Nic) -> (usize, usize) {
        self.send_prefix(nic, self.len)
    }

    #[inline]
    fn send_prefix(&mut self, nic: &Nic, count: usize) -> (usize, usize) {
        let answer = unsafe { nic.transmit_some_raw(&self.frames[..count]) };
        assert!(answer.queued <= answer.taken && answer.taken <= count);
        // The unoffered suffix stays behind any refused frames.
        self.frames.copy_within(answer.taken..self.len, 0);
        self.len -= answer.taken;
        (answer.taken, answer.queued)
    }

    /// Submit only the prefix within the caller's budget. A deferred
    /// batch may have been built while more room was available.
    #[inline]
    pub fn send_some_with_id(&mut self, nic: &Nic, id: u64, bytes: u32, limit: usize) -> (usize, usize) {
        let count = self.len.min(limit);
        if count == 0 {
            return (0, 0);
        }
        let bytes = if count == self.len { bytes } else { self.prefix_bytes(count) };
        let _span = crate::trace::VnetIoSpan::new(crate::trace::VnetIoStage::NicTx, id, bytes,
            u16::try_from(count).unwrap_or(u16::MAX), 0, 0);
        self.send_prefix(nic, count)
    }

    /// Bytes in the frames still held.
    #[inline]
    pub fn bytes(&self) -> u32 {
        self.prefix_bytes(self.len)
    }

    fn prefix_bytes(&self, count: usize) -> u32 {
        self.frames[..count].iter().fold(0u32, |total, &handle| {
            let len = unsafe { net::kernel_netframe_len(handle) };
            total.saturating_add(u32::try_from(len).unwrap_or(u32::MAX))
        })
    }
}

impl<const N: usize> Drop for TxBatch<N> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Reference-counted network frame buffer.
/// `Drop` calls `kernel_netframe_put`, which frees the frame when the
/// refcount reaches zero.
pub struct NetFrame {
    /// Never zero, so that a slot that may hold a frame -- a ring's shadow of
    /// what is posted -- is no bigger than the frame's own word
    handle: core::num::NonZeroUsize,
}

impl NetFrame {
    #[inline]
    fn raw(&self) -> usize {
        self.handle.get()
    }

    /// A frame to transmit, room for `data_len` bytes -- zeroed, and no more:
    /// from the frame pool -- a per-CPU cache, no allocator -- whenever it
    /// fits one, which gives frames back as their last user left them, so
    /// the room is cleared and the frame held to it (`data_raw_mut`,
    /// `set_len`): what was not written cannot go out with what was. `len()`
    /// is 0 until `set_len`. None past 2048 bytes, the most a frame holds: a
    /// frame is one run of physical memory, which a device is pointed at
    /// whole (`data_phys`).
    #[inline]
    pub fn alloc_tx(data_len: usize) -> Option<Self> {
        let h = net::kernel_netframe_alloc_tx(data_len);
        core::num::NonZeroUsize::new(h).map(|handle| Self { handle })
    }

    /// A reference of the caller's own to a frame the kernel lent: what
    /// `Lent::retain` is made of.
    ///
    /// # Safety
    /// `handle` must be a frame alive for the call -- the one a listener was
    /// handed.
    #[inline]
    unsafe fn retain(handle: usize) -> Self {
        unsafe { net::kernel_netframe_get(handle) };
        Self { handle: Self::word(handle) }
    }

    /// The bytes of a frame the kernel lent, without taking it: what
    /// `Lent::bytes` is made of.
    ///
    /// # Safety
    /// `handle` must be a frame that outlives the slice and that nobody
    /// writes meanwhile.
    #[inline]
    unsafe fn lent<'a>(handle: usize) -> &'a [u8] {
        let ptr = unsafe { net::kernel_netframe_data(handle) };
        let len = unsafe { net::kernel_netframe_len(handle) };
        unsafe { core::slice::from_raw_parts(ptr, len) }
    }

    /// Slice of the received/transmitted data (length = `self.len()`).
    ///
    /// Note: for a freshly allocated RX frame `len()` is 0 until `set_len` is
    /// called. Use `data_raw_mut(capacity)` to access the full buffer before
    /// the length is known (e.g. for memcpy-based drivers).
    #[inline]
    pub fn data(&self) -> &[u8] {
        let ptr = unsafe { net::kernel_netframe_data(self.raw()) };
        let len = unsafe { net::kernel_netframe_len(self.raw()) };
        unsafe { core::slice::from_raw_parts(ptr, len) }
    }

    /// Mutable slice of the received/transmitted data (length = `self.len()`).
    /// See `data()` for the note on freshly allocated RX frames.
    #[inline]
    pub fn data_mut(&mut self) -> &mut [u8] {
        let ptr = unsafe { net::kernel_netframe_data(self.raw()) };
        let len = unsafe { net::kernel_netframe_len(self.raw()) };
        unsafe { core::slice::from_raw_parts_mut(ptr, len) }
    }

    /// Mutable slice of the allocated buffer, up to `capacity` bytes of it --
    /// fewer if the frame has room for fewer: a frame from `alloc_tx` has the
    /// room it asked for, one it was lent its whole buffer.
    ///
    /// Use this when you need to write into a freshly allocated frame before
    /// calling `set_len`.
    #[inline]
    pub fn data_raw_mut(&mut self, capacity: usize) -> &mut [u8] {
        let ptr = unsafe { net::kernel_netframe_data(self.raw()) };
        let room = unsafe { net::kernel_netframe_capacity(self.raw()) };
        unsafe { core::slice::from_raw_parts_mut(ptr, capacity.min(room)) }
    }

    /// Physical address of the data buffer, the start of one run of physical
    /// memory as long as the frame's room: what a DMA descriptor is given,
    /// with the frame's length.
    #[inline]
    pub fn data_phys(&self) -> u64 {
        unsafe { net::kernel_netframe_data_phys(self.raw()) }
    }

    /// Current valid data length (0 for a freshly allocated RX frame).
    #[inline]
    pub fn len(&self) -> usize {
        unsafe { net::kernel_netframe_len(self.raw()) }
    }

    /// The frame's length from now on: never past its room (`data_raw_mut`).
    #[inline]
    pub fn set_len(&mut self, len: usize) {
        unsafe { net::kernel_netframe_set_len(self.raw(), len) }
    }

    /// The frame as the word the kernel takes one by, its reference with it:
    /// given to `kernel_net_submit_tx`, or taken back by `from_raw`. Nothing
    /// outside this file needs the word -- a frame goes out through
    /// `Nic::transmit` or a `TxBatch`.
    #[inline]
    fn into_raw(self) -> usize {
        let h = self.raw();
        core::mem::forget(self);
        h
    }

    /// The frame `into_raw` made a word of.
    ///
    /// # Safety
    /// `handle` came from `into_raw` and is not used again.
    #[inline]
    unsafe fn from_raw(handle: usize) -> Self {
        Self { handle: Self::word(handle) }
    }

    /// A frame's word. Zero is the kernel's "no frame" and never a frame:
    /// a caller that passes it has broken what `retain` and `from_raw` ask,
    /// and is told so rather than left holding a frame that is not one.
    #[inline]
    fn word(handle: usize) -> core::num::NonZeroUsize {
        core::num::NonZeroUsize::new(handle).expect("a frame handle is never 0")
    }
}

impl Drop for NetFrame {
    fn drop(&mut self) {
        unsafe { net::kernel_netframe_put(self.raw()) }
    }
}

/// Whether the receive path is keeping up, summed over every device: frames
/// the pool could not supply, frames out of it now, and how often the tick
/// had to find the frames an interrupt should have announced.
pub fn rx_stats() -> RxStats {
    net::kernel_net_rx_stats()
}

/// The DNS server this machine was given -- its resolver's, or its DHCP
/// lease's -- host byte order. None when it was given none.
pub fn dns_server() -> Option<u32> {
    let ip = net::kernel_net_dns_server();
    if ip == 0 { None } else { Some(ip) }
}

/// `rxpoll=on`: the tick is to look at the receive path as well as the
/// NIC's own interrupt. Off unless asked for.
pub fn rx_poll_on() -> bool {
    net::kernel_param_rxpoll_on() != 0
}

/// `netconsole=ip:port` and `nctail=N`, off the kernel command line: the
/// collector's address (host byte order), its port, and the backlog cap in
/// KiB. None when no netconsole was asked for.
pub fn netconsole_params() -> Option<(u32, u16, usize)> {
    let (mut ip, mut port, mut tail_kb) = (0u32, 0u16, 0usize);
    if unsafe { net::kernel_netconsole_params(&mut ip, &mut port, &mut tail_kb) } == 0 {
        None
    } else {
        Some((ip, port, tail_kb))
    }
}

/// Every message the kernel log already holds, oldest first, handed to
/// `line` one at a time.
pub fn replay_kernel_log(line: &mut dyn FnMut(&[u8])) {
    extern "C" fn each(ctx: *mut u8, s: *const u8, len: usize) {
        if s.is_null() || len == 0 {
            return;
        }
        /* `ctx` is the `&mut dyn FnMut` below, alive for the whole replay,
         * and the kernel calls back on this same stack. */
        let line = unsafe { &mut *(ctx as *mut &mut dyn FnMut(&[u8])) };
        line(unsafe { core::slice::from_raw_parts(s, len) });
    }

    let mut line = line;
    let ctx = &mut line as *mut &mut dyn FnMut(&[u8]) as *mut u8;
    unsafe { net::kernel_dmesg_replay(each, ctx) };
}

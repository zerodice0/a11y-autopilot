//! ScreenCaptureKit output audio without a video or microphone stream.

use std::ffi::c_void;
use std::io::Write;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use block2::RcBlock;
use core_foundation_sys::base::CFRelease;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass};
use objc2_foundation::{NSArray, NSError, NSObject};

use super::capture;
use crate::backend::{
    allow_system_audio, BackendError, BackendResult, ErrorKind, AUDIO_FRAME_BYTES, AUDIO_RATE,
};

const AUDIO: isize = 1; // SCStreamOutputTypeAudio, not Screen or Microphone.
const WAIT: Duration = Duration::from_secs(5);
const FIRST_SAMPLE: Duration = Duration::from_secs(2);

static FRAMEWORK: LazyLock<bool> = LazyLock::new(|| {
    // Keep the framework loaded so runtime classes and queued callbacks remain valid.
    !unsafe {
        libc::dlopen(
            c"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        )
    }
    .is_null()
});

pub(super) fn support() -> BackendResult<()> {
    allow_system_audio()?;
    if !*FRAMEWORK
        || AnyClass::get(c"SCStreamConfiguration")
            .is_none_or(|class| class.instance_method(sel!(setCapturesAudio:)).is_none())
    {
        return Err(BackendError::unsupported(
            "system audio recording requires ScreenCaptureKit audio support (macOS 13 or newer)",
        ));
    }
    if !capture::screen_recording_granted() {
        return Err(BackendError::new(ErrorKind::Permission,
            "enable Screen & System Audio Recording for the app that launched the MCP server; this tool does not request permissions"));
    }
    Ok(())
}

pub(super) fn record(
    frames: u32,
    output: &mut dyn Write,
    cancelled: &dyn Fn() -> bool,
) -> BackendResult<()> {
    autoreleasepool(|_| {
        let content = get_content(cancelled)?;
        let mut session = Session::start(&content.0)?;
        let first = match session.samples(Instant::now() + FIRST_SAMPLE, cancelled) {
            Err(e) if e.kind == ErrorKind::Busy => {
                // ReplayKit can start its device but lose the remote sample
                // queue during startup. Reopen only if no audio was delivered.
                drop(session);
                session = Session::start(&content.0)?;
                session.samples(Instant::now() + WAIT, cancelled)?
            }
            result => result?,
        };
        let deadline = Instant::now()
            + WAIT
            + Duration::from_secs_f64(f64::from(frames) / f64::from(AUDIO_RATE));
        let mut left = frames as usize * AUDIO_FRAME_BYTES;
        let mut pcm = first;
        loop {
            let len = left.min(pcm.len());
            output
                .write_all(&pcm[..len])
                .map_err(|e| BackendError::failed(format!("writing PCM samples: {e}")))?;
            left -= len;
            if left == 0 {
                return Ok(());
            }
            pcm = session.samples(deadline, cancelled)?;
        }
    })
}

struct Session {
    _stream: Stream,
    receiver: Receiver<Result<Vec<u8>, String>>,
    overrun: Arc<AtomicBool>,
}

impl Session {
    fn start(content: &AnyObject) -> BackendResult<Self> {
        let (sender, receiver) = mpsc::sync_channel(32);
        let overrun = Arc::new(AtomicBool::new(false));
        let stream = Stream::open(
            content,
            Samples {
                sender: sender.clone(),
                overrun: Arc::clone(&overrun),
            },
        )?;
        let complete = RcBlock::new(move |error: *mut NSError| {
            if let Err(message) = completion(error) {
                let _ = sender.try_send(Err(message));
            }
        });
        // The serial audio queue can deliver samples independently of the
        // start completion. The framework copies the block for async use.
        unsafe {
            let _: () = msg_send![&stream.inner, startCaptureWithCompletionHandler: &*complete];
        }
        Ok(Self {
            _stream: stream,
            receiver,
            overrun,
        })
    }

    fn samples(&self, deadline: Instant, cancelled: &dyn Fn() -> bool) -> BackendResult<Vec<u8>> {
        loop {
            let pcm = receive(
                &self.receiver,
                deadline,
                cancelled,
                "read system audio samples",
            )?
            .map_err(BackendError::failed)?;
            if self.overrun.load(Ordering::Relaxed) {
                return Err(BackendError::failed(
                    "system audio recording fell behind the input stream",
                ));
            }
            if !pcm.is_empty() {
                return Ok(pcm);
            }
        }
    }
}

fn completion(error: *mut NSError) -> Result<(), String> {
    // SAFETY: the callback owns the NSError for the duration of this call.
    unsafe { error.as_ref() }.map_or(Ok(()), |e| Err(e.localizedDescription().to_string()))
}

fn receive<T>(
    receiver: &Receiver<T>,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
    action: &str,
) -> BackendResult<T> {
    loop {
        if cancelled() {
            return Err(BackendError::failed("system audio recording was cancelled"));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(BackendError::new(
                ErrorKind::Busy,
                format!("ScreenCaptureKit did not {action} in time"),
            ));
        }
        match receiver.recv_timeout(left.min(Duration::from_millis(10))) {
            Ok(value) => return Ok(value),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(BackendError::failed(format!(
                    "ScreenCaptureKit could not {action}"
                )))
            }
        }
    }
}

struct Shareable(Retained<AnyObject>);
// SCShareableContent is an immutable snapshot; ScreenCaptureKit delivers it
// from its worker queue, and the capture API takes it on a different thread.
unsafe impl Send for Shareable {}

fn get_content(cancelled: &dyn Fn() -> bool) -> BackendResult<Shareable> {
    let class = AnyClass::get(c"SCShareableContent")
        .ok_or_else(|| BackendError::unsupported("ScreenCaptureKit is unavailable"))?;
    let (tx, rx) = mpsc::sync_channel(1);
    let done = RcBlock::new(move |content: *mut AnyObject, error: *mut NSError| {
        let status = completion(error).and_then(|()| {
            // SAFETY: ScreenCaptureKit supplied a live immutable object for this callback.
            unsafe { Retained::retain(content) }
                .map(Shareable)
                .ok_or_else(|| "ScreenCaptureKit returned no shareable content".into())
        });
        let _ = tx.try_send(status);
    });
    // SAFETY: the dynamically loaded class supports this documented class method.
    unsafe {
        let _: () = msg_send![class, getShareableContentExcludingDesktopWindows: Bool::YES,
            onScreenWindowsOnly: Bool::YES, completionHandler: &*done];
    }
    receive(
        &rx,
        Instant::now() + WAIT,
        cancelled,
        "list shareable content",
    )?
    .map_err(BackendError::failed)
}

struct Samples {
    sender: SyncSender<Result<Vec<u8>, String>>,
    overrun: Arc<AtomicBool>,
}

// The object has no AppKit state; the serial dispatch queue calls its one method.
define_class!(
    #[unsafe(super(NSObject))]
    #[name = "A11yAutopilotSystemAudioOutput"]
    #[ivars = Samples]
    struct AudioOutput;

    impl AudioOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn sample(&self, _stream: *mut AnyObject, sample: *mut c_void, kind: isize) {
            if kind == AUDIO {
                let samples = self.ivars();
                if let Err(TrySendError::Full(_)) = samples.sender.try_send(pcm(sample)) {
                    samples.overrun.store(true, Ordering::Relaxed);
                }
            }
        }
    }
);

struct Stream {
    inner: Retained<AnyObject>,
    _output: Retained<AudioOutput>,
    _queue: Queue,
}

impl Stream {
    fn open(content: &AnyObject, samples: Samples) -> BackendResult<Self> {
        let unknown = || BackendError::unsupported("ScreenCaptureKit is unavailable");
        let filter_class = AnyClass::get(c"SCContentFilter").ok_or_else(unknown)?;
        let config_class = AnyClass::get(c"SCStreamConfiguration").ok_or_else(unknown)?;
        let stream_class = AnyClass::get(c"SCStream").ok_or_else(unknown)?;
        // SAFETY: methods and argument types follow ScreenCaptureKit's public interfaces.
        unsafe {
            let displays: Retained<NSArray<AnyObject>> = msg_send![content, displays];
            let display = displays
                .firstObject()
                .ok_or_else(|| BackendError::failed("ScreenCaptureKit found no display"))?;
            let excluded = NSArray::<AnyObject>::new();
            let filter: Option<Retained<AnyObject>> = msg_send![msg_send![filter_class, alloc], initWithDisplay: &*display, excludingApplications: &*excluded, exceptingWindows: &*excluded];
            let filter = filter.ok_or_else(|| {
                BackendError::failed("cannot create the ScreenCaptureKit content filter")
            })?;
            let config: Retained<AnyObject> = msg_send![config_class, new];
            let _: () = msg_send![&config, setWidth: 2usize];
            let _: () = msg_send![&config, setHeight: 2usize];
            let _: () = msg_send![&config, setCapturesAudio: Bool::YES];
            let _: () = msg_send![&config, setSampleRate: AUDIO_RATE as isize];
            let _: () = msg_send![&config, setChannelCount: 2isize];
            let inner: Option<Retained<AnyObject>> = msg_send![msg_send![stream_class, alloc], initWithFilter: &*filter,
                configuration: &*config, delegate: ptr::null::<AnyObject>()];
            let inner = inner.ok_or_else(|| {
                BackendError::failed("cannot create the ScreenCaptureKit audio stream")
            })?;
            let output: Retained<AudioOutput> =
                msg_send![super(AudioOutput::alloc().set_ivars(samples)), init];
            let queue = Queue(dispatch_queue_create(
                c"io.github.zerodice0.A11yAutopilot.audio".as_ptr(),
                ptr::null(),
            ));
            if queue.0.is_null() {
                return Err(BackendError::failed(
                    "cannot create the system audio callback queue",
                ));
            }
            let mut error: *mut NSError = ptr::null_mut();
            let added: Bool = msg_send![&inner, addStreamOutput: &*output, type: AUDIO,
                sampleHandlerQueue: queue.0.cast::<AnyObject>(), error: &mut error as *mut *mut NSError];
            if !added.as_bool() {
                return Err(BackendError::failed(
                    completion(error)
                        .err()
                        .unwrap_or_else(|| "cannot add the system audio output".into()),
                ));
            }
            Ok(Self {
                inner,
                _output: output,
                _queue: queue,
            })
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // The framework retains the output and its queue while processing the
        // async stop. No callback borrows the file or the request's stack.
        let done = RcBlock::new(|_: *mut NSError| {});
        unsafe {
            let _: () = msg_send![&self.inner, stopCaptureWithCompletionHandler: &*done];
        }
    }
}

struct Queue(*mut c_void);
impl Drop for Queue {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a successful dispatch_queue_create returns an owned queue.
            unsafe { dispatch_release(self.0) };
        }
    }
}

extern "C" {
    fn dispatch_queue_create(label: *const libc::c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(queue: *mut c_void);
}

#[repr(C)]
struct Format {
    sample_rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

#[repr(C)]
struct Buffer {
    channels: u32,
    data_bytes: u32,
    data: *const u8,
}

#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [Buffer; 2],
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetFormatDescription(sample: *mut c_void) -> *const c_void;
    fn CMAudioFormatDescriptionGetStreamBasicDescription(desc: *const c_void) -> *const Format;
    fn CMSampleBufferGetNumSamples(sample: *mut c_void) -> isize;
    fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample: *mut c_void,
        list_size_needed: *mut usize,
        list: *mut BufferList,
        list_size: usize,
        structure_allocator: *const c_void,
        block_allocator: *const c_void,
        flags: u32,
        block: *mut *const c_void,
    ) -> i32;
}

struct Block(*const c_void);
impl Drop for Block {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the CoreMedia call transfers this reference to the caller.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn pcm(sample: *mut c_void) -> Result<Vec<u8>, String> {
    const FLOAT: u32 = 1;
    const BIG_ENDIAN: u32 = 1 << 1;
    const SIGNED: u32 = 1 << 2;
    const PLANAR: u32 = 1 << 5;
    if sample.is_null() {
        return Err("ScreenCaptureKit returned a null audio buffer".into());
    }
    // SAFETY: buffers are owned by ScreenCaptureKit for the duration of the callback.
    unsafe {
        let desc = CMSampleBufferGetFormatDescription(sample);
        let format = (!desc.is_null())
            .then(|| CMAudioFormatDescriptionGetStreamBasicDescription(desc).as_ref())
            .flatten()
            .ok_or("ScreenCaptureKit did not describe the audio format")?;
        let is_float = format.flags & FLOAT != 0;
        let planar = format.flags & PLANAR != 0;
        let stride = if planar { 1 } else { 2 };
        let size = if is_float { 4 } else { 2 };
        if format.id != u32::from_be_bytes(*b"lpcm")
            || format.flags & BIG_ENDIAN != 0
            || format.sample_rate != f64::from(AUDIO_RATE)
            || format.channels != 2
            || format.bits != 8 * size as u32
            || format.bytes_per_frame != (stride * size) as u32
            || (!is_float && format.flags & SIGNED == 0)
        {
            return Err("ScreenCaptureKit returned an unsupported audio sample format".into());
        }
        let count = CMSampleBufferGetNumSamples(sample);
        if count == 0 {
            return Ok(Vec::new());
        }
        if !(1..=AUDIO_RATE as isize).contains(&count) {
            return Err("ScreenCaptureKit returned an invalid audio sample count".into());
        }
        let count = count as usize;
        let mut list: BufferList = std::mem::zeroed();
        let mut block = Block(ptr::null());
        let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sample,
            ptr::null_mut(),
            &mut list,
            std::mem::size_of::<BufferList>(),
            ptr::null(),
            ptr::null(),
            0,
            &mut block.0,
        );
        if status != 0 || list.count != if planar { 2 } else { 1 } {
            return Err(format!(
                "ScreenCaptureKit returned no PCM buffer (OSStatus {status})"
            ));
        }
        let bytes = count * stride * size;
        if list.buffers[..list.count as usize]
            .iter()
            .any(|b| b.data.is_null() || (b.data_bytes as usize) < bytes)
        {
            return Err("ScreenCaptureKit returned an incomplete PCM buffer".into());
        }
        if !is_float && !planar {
            return Ok(std::slice::from_raw_parts(list.buffers[0].data, bytes).to_vec());
        }
        let mut pcm = Vec::with_capacity(count * AUDIO_FRAME_BYTES);
        for i in 0..count {
            for channel in 0..2 {
                let data = if planar {
                    list.buffers[channel].data.add(i * size)
                } else {
                    list.buffers[0].data.add((i * 2 + channel) * size)
                };
                let value = if is_float {
                    (data.cast::<f32>().read_unaligned() * 32768.0).round() as i16
                } else {
                    data.cast::<i16>().read_unaligned()
                };
                pcm.extend_from_slice(&value.to_le_bytes());
            }
        }
        Ok(pcm)
    }
}

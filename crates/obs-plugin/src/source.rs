use crate::devices::{Device, Devices};
use crate::obs::{self, Audio, Data, Frame, Properties, Property, media, sys, text};
use mobcam_core::clock::Clock;
use mobcam_core::ffmpeg::{self, sys as av};
use mobcam_core::protocol::{AUDIO_CODEC_AAC_LC, AudioConfig, DEFAULT_PORT, DeviceHello};
use mobcam_core::session::{Handler, Session, Sink};
use mobcam_core::usbmux::{self, Abort};
use mobcam_core::{Changed, Level, log, panic};
use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const SETTING_DEVICE: &CStr = c"device";
const SETTING_PORT: &CStr = c"port";
const SETTING_HARDWARE_DECODE: &CStr = c"hardware_decode";
const SETTING_BUFFERING: &CStr = c"buffering";
const SETTING_AUDIO_OFFSET: &CStr = c"audio_offset";
const SETTING_AUDIO_AUTO_DELAY: &CStr = c"audio_auto_delay";
const SETTING_CLEAR_ON_DISCONNECT: &CStr = c"clear_on_disconnect";
const SETTING_DISCONNECT_WHEN_HIDDEN: &CStr = c"disconnect_when_hidden";
const RECONNECT_DELAY: Duration = Duration::from_millis(1000);
const QUEUE_WARNING_NS: u64 = 100 * 1000 * 1000;
const QUEUE_WARNING_INTERVAL_NS: u64 = 5 * 1000 * 1000 * 1000;
const AAC_PRIMING_SAMPLES: i64 = 2112;

struct Shared {
    source: obs::Source,
    stopping: AtomicBool,
    clear_on_disconnect: AtomicBool,
    audio_offset_ns: AtomicI64,
    audio_auto_delay: AtomicBool,
    wakeup: (Mutex<()>, Condvar),
    devices: Mutex<Devices>,
}

impl Shared {
    fn set_stopping(&self, value: bool) {
        let (lock, condvar) = &self.wakeup;
        {
            let _guard = lock.lock();
            self.stopping.store(value, Ordering::Relaxed);
        }
        condvar.notify_all();
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    fn remember(&self, serial: &str, name: &str) {
        if let Ok(mut devices) = self.devices.lock() {
            devices.remember(serial, name);
        }
    }

    fn clear_video(&self) {
        if !self.clear_on_disconnect.load(Ordering::Relaxed) {
            return;
        }
        self.source.clear_video();
    }

    fn load(&self, settings: &Data) {
        if let Ok(mut devices) = self.devices.lock() {
            devices.load(settings);
        }
    }

    fn save(&self, settings: &Data) {
        if let Ok(devices) = self.devices.lock() {
            devices.save(settings);
        }
    }
}

impl Abort for Shared {
    fn aborted(&self) -> bool {
        self.is_stopping()
    }
}

struct Output {
    shared: Arc<Shared>,
    clock: Clock,
    serial: String,
    warned_ns: u64,
    logged_pixel_format: Changed<av::AVPixelFormat>,
    logged_sample_format: Changed<av::AVSampleFormat>,
    logged_channels: Changed<i32>,
    audio_codec: u8,
    audio_sample_rate: i32,
    logged_priming: bool,
}

impl Output {
    fn new(shared: Arc<Shared>, serial: String) -> Self {
        Self {
            shared,
            clock: Clock::default(),
            serial,
            warned_ns: 0,
            logged_pixel_format: Changed::default(),
            logged_sample_format: Changed::default(),
            logged_channels: Changed::default(),
            audio_codec: AUDIO_CODEC_AAC_LC,
            audio_sample_rate: 0,
            logged_priming: false,
        }
    }

    fn timestamp(&mut self, pts_us: u64, now: u64, audio: bool) -> u64 {
        let timestamp = self.clock.timestamp(pts_us, || now);
        if !audio {
            return timestamp;
        }
        let offset = self.shared.audio_offset_ns.load(Ordering::Relaxed) + self.priming_ns();
        (timestamp as i64).saturating_add(offset).max(0) as u64
    }

    fn priming_ns(&self) -> i64 {
        if self.audio_codec != AUDIO_CODEC_AAC_LC
            || self.audio_sample_rate <= 0
            || !self.shared.audio_auto_delay.load(Ordering::Relaxed)
        {
            return 0;
        }
        -AAC_PRIMING_SAMPLES * 1_000_000_000 / i64::from(self.audio_sample_rate)
    }

    fn note_queue(&mut self, now: u64, delay_ns: u64) {
        if delay_ns < QUEUE_WARNING_NS || now.saturating_sub(self.warned_ns) < QUEUE_WARNING_INTERVAL_NS {
            return;
        }
        self.warned_ns = now;
        log!(
            Level::Warning,
            "video is {} ms behind the fastest frame seen, so the pipeline is queueing",
            delay_ns / 1_000_000
        );
    }
}

impl Sink for Output {
    fn audio_config(&mut self, config: &AudioConfig<'_>) {
        self.audio_codec = config.codec;
        self.audio_sample_rate = config.sample_rate;
        let priming = self.priming_ns();
        if !self.logged_priming && priming != 0 {
            self.logged_priming = true;
            log!(
                Level::Info,
                "compensating {:.1} ms of AAC encoder priming at {} Hz",
                -priming as f64 / 1_000_000.0,
                config.sample_rate
            );
        }
    }

    fn video(&mut self, source: &ffmpeg::Frame) {
        let Some((format, format_is_full_range)) = media::video_format(source.pixel_format()) else {
            if self.logged_pixel_format.changed(source.pixel_format()) {
                log!(
                    Level::Warning,
                    "unsupported pixel format {}",
                    ffmpeg::pixel_format_name(source.pixel_format())
                );
            }
            return;
        };
        let full_range = format_is_full_range || source.is_full_range();
        let now = obs::now_ns();
        let timestamp = self.timestamp(source.pts() as u64, now, false);
        self.note_queue(now, now.saturating_sub(timestamp));
        let mut frame = Frame {
            format,
            width: source.width() as u32,
            height: source.height() as u32,
            full_range,
            trc: media::transfer(source),
            timestamp,
            ..Default::default()
        };
        for plane in 0..(sys::MAX_AV_PLANES as usize).min(ffmpeg::Frame::PLANES) {
            let (data, linesize) = source.plane(plane);
            frame.data[plane] = data;
            frame.linesize[plane] = linesize as u32;
        }
        media::set_color_parameters(&mut frame, media::colorspace(source), full_range);
        self.shared.source.output_video(&frame);
    }

    fn audio(&mut self, source: &ffmpeg::Frame) {
        let Some(format) = media::audio_format(source.sample_format()) else {
            if self.logged_sample_format.changed(source.sample_format()) {
                log!(
                    Level::Warning,
                    "unsupported sample format {}",
                    ffmpeg::sample_format_name(source.sample_format())
                );
            }
            return;
        };
        let channels = source.channels();
        let Some(speakers) = media::speakers(channels) else {
            if self.logged_channels.changed(channels) {
                log!(Level::Warning, "unsupported channel count {channels}");
            }
            return;
        };
        let timestamp = self.timestamp(source.pts() as u64, obs::now_ns(), true);
        let mut audio = Audio {
            format,
            speakers,
            frames: source.samples() as u32,
            samples_per_sec: source.sample_rate() as u32,
            timestamp,
            ..Default::default()
        };
        let planes = source.audio_planes().min(sys::MAX_AV_PLANES as usize);
        for plane in 0..planes {
            audio.data[plane] = source.audio_plane(plane);
        }
        self.shared.source.output_audio(&audio);
    }
}

impl Handler for Output {
    fn hello(&mut self, hello: &DeviceHello) {
        self.shared.remember(&self.serial, &hello.name);
    }
}

struct Worker {
    shared: Arc<Shared>,
    session: Session,
}

impl Worker {
    fn new(shared: Arc<Shared>, session: Session) -> Self {
        Self { shared, session }
    }

    fn run(mut self) {
        while !self.shared.is_stopping() {
            self.connect();
            if self.shared.is_stopping() {
                break;
            }
            self.wait_before_reconnecting();
        }
    }

    fn connect(&mut self) {
        let output = self.session.attempt(self.shared.as_ref(), |serial| {
            Output::new(self.shared.clone(), serial.to_string())
        });
        if output.is_some() {
            self.shared.clear_video();
        }
    }

    fn wait_before_reconnecting(&self) {
        let (lock, condvar) = &self.shared.wakeup;
        let Ok(guard) = lock.lock() else {
            return;
        };
        let _ = condvar.wait_timeout_while(guard, RECONNECT_DELAY, |_| !self.shared.is_stopping());
    }
}

struct Source {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    serial: String,
    port: u16,
    hardware_decode: bool,
    disconnect_when_hidden: bool,
}

impl Source {
    fn new(source: obs::Source, settings: &Data) -> Self {
        let mut source = Self {
            shared: Arc::new(Shared {
                source,
                stopping: AtomicBool::new(false),
                clear_on_disconnect: AtomicBool::new(true),
                audio_offset_ns: AtomicI64::new(0),
                audio_auto_delay: AtomicBool::new(true),
                wakeup: (Mutex::new(()), Condvar::new()),
                devices: Mutex::new(Devices::default()),
            }),
            thread: None,
            serial: String::new(),
            port: DEFAULT_PORT,
            hardware_decode: false,
            disconnect_when_hidden: false,
        };
        source.shared.load(settings);
        source.update(settings);
        source
    }

    fn start(&mut self) {
        if self.thread.is_some() {
            return;
        }
        let Some(session) = Session::new(self.serial.clone(), self.port, self.hardware_decode, true) else {
            log!(Level::Error, "failed to create the session");
            return;
        };
        self.shared.set_stopping(false);
        let worker = Worker::new(self.shared.clone(), session);
        match std::thread::Builder::new()
            .name(String::from("mobcam"))
            .spawn(|| panic::guard("the receive thread", (), || worker.run()))
        {
            Ok(thread) => self.thread = Some(thread),
            Err(_) => log!(Level::Error, "failed to start the receive thread"),
        }
    }

    fn stop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.shared.set_stopping(true);
        let _ = thread.join();
        self.shared.clear_video();
    }

    fn update(&mut self, settings: &Data) {
        let serial = settings.string(SETTING_DEVICE);
        let port = settings.int(SETTING_PORT) as u16;
        let hardware_decode = settings.bool(SETTING_HARDWARE_DECODE);
        let buffering = settings.bool(SETTING_BUFFERING);
        let disconnect_when_hidden = settings.bool(SETTING_DISCONNECT_WHEN_HIDDEN);
        self.shared
            .clear_on_disconnect
            .store(settings.bool(SETTING_CLEAR_ON_DISCONNECT), Ordering::Relaxed);
        self.shared.audio_offset_ns.store(
            settings.int(SETTING_AUDIO_OFFSET).saturating_mul(1_000_000),
            Ordering::Relaxed,
        );
        self.shared
            .audio_auto_delay
            .store(settings.bool(SETTING_AUDIO_AUTO_DELAY), Ordering::Relaxed);
        self.shared.source.set_async_unbuffered(!buffering);
        let restart = port != self.port || hardware_decode != self.hardware_decode || serial != self.serial;
        if restart {
            self.stop();
            self.serial = serial;
            self.port = port;
            self.hardware_decode = hardware_decode;
        }
        self.disconnect_when_hidden = disconnect_when_hidden;
        let showing = self.shared.source.showing();
        if !disconnect_when_hidden || showing {
            self.start();
        } else {
            self.stop();
        }
    }
}

impl Source {
    fn obs_update(&mut self, settings: &Data) {
        self.update(settings);
    }

    fn obs_show(&mut self) {
        if self.disconnect_when_hidden {
            self.start();
        }
    }

    fn obs_hide(&mut self) {
        if self.disconnect_when_hidden {
            self.stop();
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop();
    }
}

fn fill_device_list(list: &mut obs::Property, shared: Option<&Shared>) {
    list.clear_list();
    list.add_translated_list_entry(text(c"Device.Automatic"), "");
    let attached = usbmux::list_attached_devices().unwrap_or_default();
    let mut without_source = Devices::default();
    let mut locked = shared.and_then(|shared| shared.devices.lock().ok());
    let known = locked.as_deref_mut().unwrap_or(&mut without_source);
    for device in &attached {
        known.remember(&device.serial, "");
    }
    let connected = |device: &Device| attached.iter().any(|found| found.serial == device.serial);
    for device in known.all().iter().filter(|device| connected(device)) {
        list.add_list_entry(&device.label(), &device.serial);
    }
    let disconnected = text(c"Device.Disconnected").to_string_lossy();
    for device in known.all().iter().filter(|device| !connected(device)) {
        let label = format!("{} - {disconnected}", device.label());
        let index = list.add_list_entry(&label, &device.serial);
        list.disable_list_entry(index, true);
    }
}

fn source_of<'a>(data: *mut c_void) -> &'a mut Source {
    unsafe { &mut *(data as *mut Source) }
}

fn shared_of<'a>(data: *mut c_void) -> Option<&'a Shared> {
    if data.is_null() {
        return None;
    }
    Some(&unsafe { &*(data as *const Source) }.shared)
}

fn obs_get_defaults(settings: Data) {
    settings.set_default_string(SETTING_DEVICE, c"");
    settings.set_default_int(SETTING_PORT, DEFAULT_PORT as i64);
    settings.set_default_bool(SETTING_HARDWARE_DECODE, true);
    settings.set_default_bool(SETTING_BUFFERING, true);
    settings.set_default_int(SETTING_AUDIO_OFFSET, 0);
    settings.set_default_bool(SETTING_AUDIO_AUTO_DELAY, true);
    settings.set_default_bool(SETTING_CLEAR_ON_DISCONNECT, true);
    settings.set_default_bool(SETTING_DISCONNECT_WHEN_HIDDEN, false);
}

fn obs_save(shared: Option<&Shared>, settings: &Data) {
    if let Some(shared) = shared {
        shared.save(settings);
    }
}

fn obs_get_properties(data: *mut c_void, shared: Option<&Shared>) -> *mut sys::obs_properties_t {
    let mut properties = Properties::new();
    let mut list = properties.add_string_list(SETTING_DEVICE, text(c"Device"));
    fill_device_list(&mut list, shared);
    unsafe { properties.add_button(c"refresh", text(c"RefreshDevices"), Some(refresh_devices_clicked), data) };
    properties.add_bool(SETTING_HARDWARE_DECODE, text(c"HardwareDecode"));
    properties
        .add_bool(SETTING_BUFFERING, text(c"Buffering"))
        .set_long_description(text(c"Buffering.Description"));
    properties
        .add_bool(SETTING_AUDIO_AUTO_DELAY, text(c"AudioAutoDelay"))
        .set_long_description(text(c"AudioAutoDelay.Description"));
    properties
        .add_int(SETTING_AUDIO_OFFSET, text(c"AudioSyncOffset"), -1000, 1000)
        .set_long_description(text(c"AudioSyncOffset.Description"));
    properties.add_bool(SETTING_CLEAR_ON_DISCONNECT, text(c"ClearOnDisconnect"));
    properties.add_bool(SETTING_DISCONNECT_WHEN_HIDDEN, text(c"DisconnectWhenHidden"));
    properties
        .add_int(SETTING_PORT, text(c"Port"), 1, 65535)
        .set_long_description(text(c"Port.Description"));
    properties.into_raw()
}

fn obs_refresh_devices_clicked(list: &mut Property, shared: Option<&Shared>) -> bool {
    fill_device_list(list, shared);
    true
}

extern "C" fn get_name(_type_data: *mut c_void) -> *const c_char {
    panic::guard("get_name", c"Mobcam".as_ptr(), || text(c"Mobcam").as_ptr())
}

extern "C" fn create(settings: *mut sys::obs_data_t, source: *mut sys::obs_source_t) -> *mut c_void {
    panic::guard("create", std::ptr::null_mut(), || {
        let source = Source::new(obs::Source::from_raw(source), &Data::from_raw(settings));
        Box::into_raw(Box::new(source)) as *mut c_void
    })
}

extern "C" fn destroy(data: *mut c_void) {
    panic::guard("destroy", (), || drop(unsafe { Box::from_raw(data as *mut Source) }))
}

extern "C" fn update(data: *mut c_void, settings: *mut sys::obs_data_t) {
    panic::guard("update", (), || source_of(data).obs_update(&Data::from_raw(settings)))
}

extern "C" fn save(data: *mut c_void, settings: *mut sys::obs_data_t) {
    panic::guard("save", (), || obs_save(shared_of(data), &Data::from_raw(settings)))
}

extern "C" fn show(data: *mut c_void) {
    panic::guard("show", (), || source_of(data).obs_show())
}

extern "C" fn hide(data: *mut c_void) {
    panic::guard("hide", (), || source_of(data).obs_hide())
}

extern "C" fn get_defaults(settings: *mut sys::obs_data_t) {
    panic::guard("get_defaults", (), || obs_get_defaults(Data::from_raw(settings)))
}

extern "C" fn get_properties(data: *mut c_void) -> *mut sys::obs_properties_t {
    panic::guard("get_properties", std::ptr::null_mut(), || {
        obs_get_properties(data, shared_of(data))
    })
}

extern "C" fn refresh_devices_clicked(
    properties: *mut sys::obs_properties_t,
    _property: *mut sys::obs_property_t,
    data: *mut c_void,
) -> bool {
    panic::guard("refresh_devices", false, || {
        let mut list = unsafe { obs::properties::get(properties, SETTING_DEVICE) };
        obs_refresh_devices_clicked(&mut list, shared_of(data))
    })
}

pub fn info() -> sys::obs_source_info {
    sys::obs_source_info {
        id: c"mobcam_source".as_ptr(),
        type_: sys::OBS_SOURCE_TYPE_INPUT,
        output_flags: sys::OBS_SOURCE_ASYNC_VIDEO | sys::OBS_SOURCE_AUDIO | sys::OBS_SOURCE_DO_NOT_DUPLICATE,
        get_name: Some(get_name),
        create: Some(create),
        destroy: Some(destroy),
        update: Some(update),
        save: Some(save),
        show: Some(show),
        hide: Some(hide),
        get_defaults: Some(get_defaults),
        get_properties: Some(get_properties),
        icon_type: sys::OBS_ICON_TYPE_CAMERA,
        ..Default::default()
    }
}

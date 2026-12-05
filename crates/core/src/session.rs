use crate::decoder::{Decoder, INPUT_PADDING};
use crate::protocol::{self, DeviceHello};
use crate::usbmux::{self, Abort, Stream};
use crate::{Level, log};
use std::time::{Duration, Instant};

pub use crate::decoder::Sink;

const DECODE_REPORT_INTERVAL: Duration = Duration::from_secs(10);
const DECODE_REPORT_THRESHOLD_NS: u64 = 5 * 1000 * 1000;
const KEYFRAME_REPORT_INTERVAL: Duration = Duration::from_secs(30);

pub trait Handler: Sink {
    fn hello(&mut self, _hello: &DeviceHello) {}
}

pub struct Session {
    decoder: Decoder,
    udid: String,
    port: u16,
    reported_failure: Option<usbmux::Error>,
}

impl Session {
    pub fn new(udid: String, port: u16, hardware: bool, audio: bool) -> Option<Self> {
        Some(Self {
            decoder: Decoder::new(hardware, audio)?,
            udid,
            port,
            reported_failure: None,
        })
    }

    pub fn attempt<H: Handler>(&mut self, abort: &dyn Abort, handler: impl FnOnce(&str) -> H) -> Option<H> {
        let (stream, serial) = match usbmux::connect_to_device(&self.udid, self.port, abort) {
            Ok(connected) => connected,
            Err(error) => {
                if error != usbmux::Error::Aborted && self.reported_failure != Some(error) {
                    self.reported_failure = Some(error);
                    log!(Level::Info, "not connected: {}", error.message());
                }
                return None;
            }
        };
        self.reported_failure = None;
        let mut handler = handler(&serial);
        let connection = Connection {
            decoder: &mut self.decoder,
            stream,
            serial,
            decoded_frames: 0,
            decoded_ns: 0,
            worst_ns: 0,
            reported: Instant::now(),
            keyframes: 0,
            keyframe_bytes: 0,
            largest_keyframe: 0,
            last_keyframe: None,
            keyframe_gap_ns: 0,
            keyframe_reported: Instant::now(),
        };
        connection.run(&mut handler, abort);
        Some(handler)
    }
}

struct Connection<'a> {
    decoder: &'a mut Decoder,
    stream: Stream,
    serial: String,
    decoded_frames: u64,
    decoded_ns: u64,
    worst_ns: u64,
    reported: Instant,
    keyframes: u64,
    keyframe_bytes: u64,
    largest_keyframe: usize,
    last_keyframe: Option<Instant>,
    keyframe_gap_ns: u64,
    keyframe_reported: Instant,
}

impl Connection<'_> {
    fn run(mut self, handler: &mut dyn Handler, abort: &dyn Abort) {
        self.receive(handler, abort);
        if !abort.aborted() {
            log!(Level::Info, "disconnected from {}", self.serial);
        }
    }

    fn note_decode(&mut self, elapsed_ns: u64) {
        self.decoded_frames += 1;
        self.decoded_ns += elapsed_ns;
        self.worst_ns = self.worst_ns.max(elapsed_ns);
        if self.reported.elapsed() < DECODE_REPORT_INTERVAL {
            return;
        }
        let average = self.decoded_ns / self.decoded_frames.max(1);
        if average > DECODE_REPORT_THRESHOLD_NS {
            log!(
                Level::Info,
                "decoding takes {:.1} ms a frame on average and {:.1} ms at worst, over {} frames",
                average as f64 / 1_000_000.0,
                self.worst_ns as f64 / 1_000_000.0,
                self.decoded_frames
            );
        }
        self.decoded_frames = 0;
        self.decoded_ns = 0;
        self.worst_ns = 0;
        self.reported = Instant::now();
    }

    fn note_keyframe(&mut self, bytes: usize) {
        let now = Instant::now();
        if let Some(previous) = self.last_keyframe {
            self.keyframe_gap_ns += now.duration_since(previous).as_nanos() as u64;
        }
        self.last_keyframe = Some(now);
        self.keyframes += 1;
        self.keyframe_bytes += bytes as u64;
        self.largest_keyframe = self.largest_keyframe.max(bytes);
        if self.keyframe_reported.elapsed() < KEYFRAME_REPORT_INTERVAL || self.keyframes < 2 {
            return;
        }
        let gaps = (self.keyframes - 1).max(1) as f64;
        log!(
            Level::Info,
            "keyframes arrive every {:.1} s, {:.0} KB on average and {:.0} KB at worst",
            self.keyframe_gap_ns as f64 / gaps / 1_000_000_000.0,
            self.keyframe_bytes as f64 / self.keyframes as f64 / 1024.0,
            self.largest_keyframe as f64 / 1024.0,
        );
        self.keyframes = 0;
        self.keyframe_bytes = 0;
        self.largest_keyframe = 0;
        self.keyframe_gap_ns = 0;
        self.last_keyframe = None;
        self.keyframe_reported = now;
    }

    fn receive(&mut self, handler: &mut dyn Handler, abort: &dyn Abort) {
        if !self.stream.write_all(&protocol::pack_host_hello()) {
            log!(Level::Warning, "failed to say hello");
            return;
        }
        self.decoder.reset();
        let mut buffer: Vec<u8> = Vec::new();
        loop {
            let mut header = [0u8; protocol::MESSAGE_HEADER_SIZE];
            if self.stream.read_exact(&mut header, abort).is_err() {
                break;
            }
            let (kind, length) = protocol::unpack_message_header(&header);
            if length > protocol::MAX_MESSAGE_SIZE {
                log!(Level::Warning, "message of {length} bytes is too big");
                break;
            }
            let payload_size = length as usize;
            buffer.resize(payload_size + INPUT_PADDING, 0);
            buffer[payload_size..].fill(0);
            if self.stream.read_exact(&mut buffer[..payload_size], abort).is_err() {
                break;
            }
            let started = Instant::now();
            let handled = self.handle_message(handler, kind, &buffer[..payload_size]);
            if kind == protocol::MESSAGE_VIDEO_FRAME {
                self.note_decode(started.elapsed().as_nanos() as u64);
                if let Some(frame) = protocol::unpack_video_frame(&buffer[..payload_size])
                    && frame.keyframe
                {
                    self.note_keyframe(frame.data.len());
                }
            }
            if !handled {
                break;
            }
        }
    }

    fn handle_message(&mut self, handler: &mut dyn Handler, kind: u8, payload: &[u8]) -> bool {
        match kind {
            protocol::MESSAGE_DEVICE_HELLO => self.handle_message_device_hello(handler, payload),
            protocol::MESSAGE_VIDEO_CONFIG => self.handle_message_video_config(payload),
            protocol::MESSAGE_VIDEO_FRAME => self.handle_message_video_frame(handler, payload),
            protocol::MESSAGE_AUDIO_CONFIG => self.handle_message_audio_config(handler, payload),
            protocol::MESSAGE_AUDIO_FRAME => self.handle_message_audio_frame(handler, payload),
            _ => true,
        }
    }

    fn handle_message_device_hello(&mut self, handler: &mut dyn Handler, payload: &[u8]) -> bool {
        let Some(hello) = protocol::unpack_device_hello(payload) else {
            log!(Level::Warning, "malformed device hello");
            return false;
        };
        log!(
            Level::Info,
            "connected to {} (Moblin {}) on {}",
            hello.name,
            hello.app_version,
            self.serial
        );
        handler.hello(&hello);
        true
    }

    fn handle_message_video_config(&mut self, payload: &[u8]) -> bool {
        match protocol::unpack_video_config(payload) {
            Some(config) => self.decoder.configure_video(&config),
            None => {
                log!(Level::Warning, "malformed video config");
                false
            }
        }
    }

    fn handle_message_video_frame(&mut self, handler: &mut dyn Handler, payload: &[u8]) -> bool {
        match protocol::unpack_video_frame(payload) {
            Some(frame) => self.decoder.decode_video(&frame, handler),
            None => {
                log!(Level::Warning, "malformed video frame");
                false
            }
        }
    }

    fn handle_message_audio_config(&mut self, handler: &mut dyn Handler, payload: &[u8]) -> bool {
        match protocol::unpack_audio_config(payload) {
            Some(config) => {
                handler.audio_config(&config);
                self.decoder.configure_audio(&config);
            }
            None => {
                log!(Level::Warning, "malformed audio config");
                return false;
            }
        }
        true
    }

    fn handle_message_audio_frame(&mut self, handler: &mut dyn Handler, payload: &[u8]) -> bool {
        match protocol::unpack_audio_frame(payload) {
            Some(frame) => self.decoder.decode_audio(&frame, handler),
            None => {
                log!(Level::Warning, "malformed audio frame");
                return false;
            }
        }
        true
    }
}

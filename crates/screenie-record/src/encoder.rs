//! Choosing the H.264 encoder, and how frames get into it.
//!
//! Frames are encoded on the GPU that holds them: the compositor renders them into GPU
//! buffers on its own GPU, and an encoder on that GPU takes them from there without a
//! copy. So the order is:
//!
//! 1. hardware encoders on the frames' GPU,
//! 2. other hardware encoders (frames get there through memory),
//! 3. software encoders.
//!
//! Hardware encoders are found in the GStreamer registry, whatever the vendor: VA-API
//! (AMD, Intel, and any other GPU with a VA driver, one element set per GPU), NVENC
//! (NVIDIA), the older gstreamer-vaapi, and V4L2 (SoCs). Software: x264, OpenH264.
//!
//! How frames get into an encoder is its [`Chain`]: VA-API's own converter, GL, or
//! scaling and conversion on the CPU. The first two take GPU buffers as well as memory,
//! and do the scaling and colour conversion on the GPU. Only VA-API's also crops them:
//! a region of an output captured whole (ext-image-copy-capture) comes as whole GPU
//! buffers that say which part to take (a `GstVideoCropMeta`), which GL ignores, so
//! for GL such frames come through memory, cropped by the capture.
//!
//! An installed element is no proof: VA-API encoders exist whenever the plugin is
//! installed, even without a capable driver. So candidates encode a few test frames,
//! best first until one works, and each verdict is cached for the life of the process.
//! [`Encoder::warm_up`] gets that done before a recording needs it. Encoders also have size
//! limits (VA-API: 128 to 4096 pixels a side), read from their pad templates, so a tiny
//! region or a native ultrawide goes to one that takes it.
//!
//! A window's GPU frames can carry the pointer to draw over them (`Frame::pointer`, as an
//! overlay composition meta), which GL draws (`gloverlaycompositor`): in the GL chain
//! before scaling, and in VA-API's by a detour through GL, handed back as DMA-BUF.
//! Frames in memory have it drawn before they're pushed (see `feed`).
//!
//! `SCREENIE_ENCODER=factory[:va|gl|cpu]` forces one, for troubleshooting.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use gst::prelude::*;
use screenie_config::{EncoderPreference, Quality};
use screenie_core::gpu::{MODIFIER_LINEAR, VENDOR_NVIDIA, fourcc, fourcc_name};
use screenie_core::{DmabufFormat, GpuDevice, GpuOffer};

/// An H.264 encoder element and how frames reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Encoder {
    pub factory: String,
    family: Family,
    pub chain: Chain,
    /// The GPU it encodes on, where known.
    pub device: Option<GpuDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Family {
    /// GStreamer's `va` plugin. `prefix` names the GPU's elements: `va` for the first,
    /// `varenderD129` for another.
    Va {
        prefix: String,
    },
    Nvenc,
    /// The older gstreamer-vaapi plugin.
    Vaapi,
    V4l2,
    X264,
    OpenH264,
}

/// How frames get from the capture into the encoder, scaled to the video's size and
/// converted to 4:2:0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Chain {
    /// VA-API's converter, on the encoder's GPU. Takes memory and GPU buffers, and crops.
    Va,
    /// GL, on the GPU GStreamer's GL runs on. Takes memory and GPU buffers, but not a
    /// part of one: `glupload`, `glcolorscale` and `glcolorconvert` ignore crop metas.
    Gl,
    /// On the CPU.
    Cpu,
}

/// The test encode's size: within every encoder's limits.
const PROBE: (u32, u32) = (320, 180);

/// DRM formats frames can come in, best first: 8-bit RGB, as screens are.
const GPU_FORMATS: [[u8; 4]; 4] = [*b"XR24", *b"AR24", *b"XB24", *b"AB24"];

impl Encoder {
    /// The best working encoder allowed by `preference` that takes `size` frames, for
    /// frames on `gpu`. Only encoders up to that one are probed.
    pub fn choose(
        preference: EncoderPreference,
        size: (u32, u32),
        gpu: Option<&GpuDevice>,
    ) -> Option<Encoder> {
        let forced = std::env::var("SCREENIE_ENCODER")
            .ok()
            .filter(|s| !s.is_empty());
        let mut all: Vec<Encoder> = discover()
            .into_iter()
            .filter(|e| match &forced {
                Some(f) => f == &e.factory || f == &format!("{}:{}", e.factory, e.chain.name()),
                None => match preference {
                    EncoderPreference::Auto => true,
                    EncoderPreference::Hardware => e.hardware(),
                    EncoderPreference::Software => !e.hardware(),
                },
            })
            .collect();
        all.sort_by_key(|e| e.tier(gpu));
        all.into_iter().find(|e| e.fits(size) && e.works())
    }

    /// Choose the encoder a recording of the screen on `gpu` (the compositor's) would
    /// get, so the probes (up to a few seconds, the first time) are done before it
    /// starts. Blocking; run it off the UI thread, e.g. while the user picks what to
    /// record.
    pub fn warm_up(preference: EncoderPreference, gpu: Option<&GpuDevice>) {
        if crate::init().is_err() {
            return;
        }
        if let Some(encoder) = Encoder::choose(preference, (1920, 1080), gpu)
            && let Some(importer) = encoder.importer(false)
        {
            importable(&importer);
        }
    }

    /// Every encoder found, with whether it works here, for diagnostics.
    pub fn survey() -> Vec<(Encoder, bool)> {
        discover()
            .into_iter()
            .map(|e| {
                let ok = e.works();
                (e, ok)
            })
            .collect()
    }

    pub fn hardware(&self) -> bool {
        !matches!(self.family, Family::X264 | Family::OpenH264)
    }

    /// For logs: `vah264enc`, `nvh264enc (gl)`.
    pub fn name(&self) -> String {
        let chain = match (&self.family, self.chain) {
            (Family::Va { .. }, Chain::Va) | (_, Chain::Cpu) => String::new(),
            (_, chain) => format!(" ({})", chain.name()),
        };
        format!("{}{chain}", self.factory)
    }

    /// Lower is better: on the frames' GPU, then other hardware, then software; then
    /// by family, GPU chains first.
    fn tier(&self, gpu: Option<&GpuDevice>) -> (u8, u8) {
        let tier = match (self.hardware(), gpu) {
            (true, Some(gpu)) if self.runs_on(gpu) => 0,
            (true, _) => 1,
            (false, _) => 2,
        };
        let family = match (&self.family, self.chain) {
            (Family::Va { .. }, _) => 0,
            (Family::Nvenc, Chain::Gl) => 1,
            (Family::Nvenc, _) => 2,
            (Family::Vaapi, _) => 3,
            (Family::V4l2, _) => 4,
            (Family::X264, _) => 5,
            (Family::OpenH264, _) => 6,
        };
        (tier, family)
    }

    /// Whether it encodes on `gpu`.
    fn runs_on(&self, gpu: &GpuDevice) -> bool {
        match (&self.family, &self.device) {
            (_, Some(device)) => device.same_as(gpu),
            // GStreamer doesn't say which NVIDIA GPU NVENC is on; one is the usual case.
            (Family::Nvenc, None) => gpu.vendor == Some(VENDOR_NVIDIA),
            _ => false,
        }
    }

    /// The GPU buffer format to take frames in from `offer`, if this encoder can: it runs
    /// on the offer's GPU, its chain imports one of the formats offered, and crops them
    /// if they're a part of their buffers. Only the layouts (modifiers) both sides take
    /// are kept. With `pointer`, frames carry a pointer to draw, which goes through GL.
    pub fn gpu_format(&self, offer: &GpuOffer, pointer: bool) -> Option<DmabufFormat> {
        if !self.runs_on(&offer.device) || gst::version() < (1, 24, 0, 0) {
            return None;
        }
        if offer.cropped && (pointer || !self.chain.crops()) {
            tracing::info!(
                "{} can't crop GPU frames; taking the region's through memory",
                self.name()
            );
            return None;
        }
        let importer = self.importer(pointer)?;
        let importable = importable(&importer);
        GPU_FORMATS.iter().map(fourcc).find_map(|code| {
            let offered = offer.formats.iter().find(|f| f.fourcc == code)?;
            let modifiers: Vec<u64> = offered
                .modifiers
                .iter()
                .copied()
                .filter(|m| importable.contains(&(code, *m)))
                .collect();
            (!modifiers.is_empty()).then_some(DmabufFormat {
                fourcc: code,
                modifiers,
            })
        })
    }

    /// The first element of its chain, if it can import GPU buffers. GL's, for frames
    /// with a `pointer` to draw.
    fn importer(&self, pointer: bool) -> Option<String> {
        match (&self.family, self.chain) {
            (Family::Va { .. }, Chain::Va) if pointer => Some("glupload".into()),
            (Family::Va { prefix }, Chain::Va) => Some(format!("{prefix}postproc")),
            (_, Chain::Gl) => Some("glupload".into()),
            _ => None,
        }
    }

    /// Whether its sink pad takes `width`×`height` frames. Unknown means yes (the
    /// pipeline will say otherwise).
    fn fits(&self, (width, height): (u32, u32)) -> bool {
        let Some(factory) = gst::ElementFactory::find(&self.factory) else {
            return false;
        };
        let within = |s: &gst::StructureRef, field: &str, v: u32| match s.value(field) {
            Ok(value) => match (value.get::<gst::IntRange<i32>>(), value.get::<i32>()) {
                (Ok(range), _) => (range.min()..=range.max()).contains(&(v as i32)),
                (_, Ok(exact)) => exact == v as i32,
                _ => true,
            },
            Err(_) => true,
        };
        factory
            .static_pad_templates()
            .iter()
            .filter(|t| t.direction() == gst::PadDirection::Sink)
            .all(|t| {
                t.caps()
                    .iter()
                    .any(|s| within(s, "width", width) && within(s, "height", height))
            })
    }

    fn works(&self) -> bool {
        static VERDICTS: OnceLock<Mutex<HashMap<(String, Chain), bool>>> = OnceLock::new();
        // Held while probing: a recording starting during a warm-up waits for its probe
        // rather than running it again.
        let mut verdicts = VERDICTS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (self.factory.clone(), self.chain);
        if let Some(&ok) = verdicts.get(&key) {
            return ok;
        }
        let ok = self.test_encode();
        tracing::debug!(encoder = self.name(), ok, "probed encoder");
        verdicts.insert(key, ok);
        ok
    }

    /// Encode a few frames the way a recording does: screen pixels in, scaled.
    fn test_encode(&self) -> bool {
        let desc = format!(
            "videotestsrc num-buffers=3 ! video/x-raw,format=BGRx,width=640,height=360,framerate=30/1 \
             ! {} ! {} ! h264parse ! fakesink",
            self.prepare(PROBE, false),
            self.element()
        );
        let Ok(pipeline) = gst::parse::launch(&desc) else {
            return false;
        };
        if let Some(encoder) = pipeline
            .downcast_ref::<gst::Bin>()
            .and_then(|b| b.by_name("encoder"))
        {
            self.configure(&encoder, Quality::Medium, 30, PROBE);
        }
        let ok = runs(&pipeline);
        if !ok {
            tracing::debug!(encoder = self.name(), %desc, "test encode failed");
        }
        ok
    }

    /// The raw format to feed it: always 4:2:0, which every player decodes (left to
    /// negotiate, videoconvert would pick 4:4:4 for RGB input).
    fn input_format(&self) -> &'static str {
        if self.family == Family::OpenH264 {
            "I420"
        } else {
            "NV12"
        }
    }

    /// The elements between the frames (screen pixels in memory or GPU buffers, of any
    /// size and the video's aspect ratio) and the encoder: scaled to `width`×`height` and
    /// converted to its input format. On the CPU, scaling comes first so the conversion
    /// has fewer pixels to do. With `pointer`, GPU frames carry a pointer, drawn by GL
    /// at the frames' own size (before scaling, like the rest of the picture).
    pub(crate) fn prepare(&self, (width, height): (u32, u32), pointer: bool) -> String {
        let format = self.input_format();
        // gloverlaycompositor only draws onto RGBA textures (see `draw_pointer`).
        const DRAW_POINTER: &str = "glcolorconvert ! video/x-raw(memory:GLMemory),format=RGBA \
             ! gloverlaycompositor name=pointer";
        match (&self.family, self.chain) {
            (Family::Va { prefix }, Chain::Va) => format!(
                "{}{prefix}postproc \
                 ! video/x-raw(memory:VAMemory),format={format},width={width},height={height},pixel-aspect-ratio=1/1",
                if pointer {
                    // Force a fresh texture even when the pointer leaves the
                    // window and the compositor passes the input straight through.
                    // Exporting that texture as-is can fail for tiled DMA-BUFs or
                    // give VA-API black frames on AMD.
                    format!(
                        "glupload ! {DRAW_POINTER} ! glcolorconvert \
                         ! video/x-raw(memory:GLMemory),format=BGRA \
                         ! gldownload ! video/x-raw(memory:DMABuf) ! "
                    )
                } else {
                    String::new()
                }
            ),
            // GL scales RGB only: scale, then convert. Encoders other than NVENC take
            // the result from memory.
            (family, Chain::Gl) => format!(
                "glupload{} ! glcolorscale \
                 ! video/x-raw(memory:GLMemory),width={width},height={height},pixel-aspect-ratio=1/1 \
                 ! glcolorconvert ! video/x-raw(memory:GLMemory),format={format}{}",
                if pointer {
                    format!(" ! {DRAW_POINTER}")
                } else {
                    String::new()
                },
                if *family == Family::Nvenc {
                    ""
                } else {
                    " ! gldownload"
                }
            ),
            _ => format!(
                "videoscale add-borders=false n-threads=0 \
                 ! video/x-raw,width={width},height={height},pixel-aspect-ratio=1/1 \
                 ! videoconvert n-threads=0 ! video/x-raw,format={format}"
            ),
        }
    }

    /// The encoder's element for a `gst::parse::launch` pipeline, named `encoder`, to be
    /// set up with [`Encoder::configure`].
    ///
    /// Hardware encoders are held to the High profile, which every player decodes: left
    /// to choose, NVENC takes the first profile downstream allows (alphabetically, so
    /// Baseline) when there are no B-frames, and Baseline's entropy coding costs a
    /// fifth more bits for the same picture. x264 picks High itself; OpenH264 only does
    /// Baseline, whatever it says.
    pub(crate) fn element(&self) -> String {
        let profile = match self.family {
            Family::Va { .. } | Family::Vaapi | Family::Nvenc => " ! video/x-h264,profile=high",
            _ => "",
        };
        format!("{} name=encoder{profile}", self.factory)
    }

    /// Set the encoder up: constant quality, no B-frames, a keyframe every two seconds.
    /// Properties are set by name where the element has them, since they differ between
    /// GStreamer versions (NVENC's changed in 1.26).
    pub(crate) fn configure(
        &self,
        element: &gst::Element,
        quality: Quality,
        fps: u32,
        (width, height): (u32, u32),
    ) {
        // Keyframes every two seconds keep seeking snappy in players and chat apps. No
        // B-frames: with variable frame rate they skew decode timestamps (and durations
        // in some players) for little gain on screen content.
        let gop = (fps.max(1) * 2).to_string();
        // Constant-quality QP for hardware encoders and CRF for x264: lower is better.
        let (qp, crf) = match quality {
            Quality::Low => (30, 28),
            Quality::Medium => (26, 23),
            Quality::High => (22, 19),
            Quality::Lossless => (16, 12),
        };
        let qp = qp.to_string();
        let set = |name: &str, value: &str| {
            if element.find_property(name).is_some() {
                element.set_property_from_str(name, value);
            }
        };
        match self.family {
            Family::Va { .. } => {
                set("rate-control", "cqp");
                set("qpi", &qp);
                set("qpp", &qp);
                set("qpb", &qp);
                set("key-int-max", &gop);
                set("b-frames", "0");
            }
            Family::Vaapi => {
                set("rate-control", "cqp");
                set("init-qp", &qp);
                set("keyframe-period", &gop);
            }
            Family::Nvenc => {
                // 1.26+ (and the old nvh264enc): rc-mode, qp-const, bframes.
                set("rc-mode", "constqp");
                set("qp-const", &qp);
                set("bframes", "0");
                set("zerolatency", "true");
                // 1.22–1.24's nvcudah264enc: rate-control, qp-i/p, b-frames.
                set("rate-control", "cqp");
                set("qp-i", &qp);
                set("qp-p", &qp);
                set("b-frames", "0");
                set("zero-reorder-delay", "true");
                set("gop-size", &gop);
                if enum_has(element, "preset", "p4") {
                    set("preset", "p4");
                }
                if enum_has(element, "tune", "low-latency") {
                    set("tune", "low-latency");
                }
            }
            Family::V4l2 => {
                // V4L2 encoders take controls, and most only do bitrate control.
                let bitrate = bits_per_second(quality, fps, (width, height));
                element.set_property_from_str(
                    "extra-controls",
                    &format!("controls,video_bitrate={bitrate},h264_i_frame_period={gop}"),
                );
            }
            Family::X264 => {
                // Faster presets above 1080p60 keep a software encode real-time.
                let heavy = width as u64 * height as u64 * fps as u64 > 1920 * 1080 * 60;
                set("speed-preset", if heavy { "superfast" } else { "veryfast" });
                set("pass", "qual");
                set("quantizer", &crf.to_string());
                // In quality mode x264enc turns `bitrate` (default 2 Mbit/s) into a VBV
                // ceiling, which starves anything that moves. At its maximum, CRF decides.
                set("bitrate", "2048000");
                set("key-int-max", &gop);
                set("bframes", "0");
                set("threads", "0");
            }
            Family::OpenH264 => {
                // openh264 only does bitrate control.
                set("rate-control", "bitrate");
                set(
                    "bitrate",
                    &bits_per_second(quality, fps, (width, height)).to_string(),
                );
                set("gop-size", &gop);
            }
        }
    }
}

impl Chain {
    pub fn name(self) -> &'static str {
        match self {
            Chain::Va => "va",
            Chain::Gl => "gl",
            Chain::Cpu => "cpu",
        }
    }

    /// Whether it takes only the part of a GPU frame its crop meta names. A chain that
    /// doesn't would scale the whole buffer into the video.
    pub fn crops(self) -> bool {
        match self {
            Chain::Va => true,
            Chain::Gl | Chain::Cpu => false,
        }
    }
}

/// Make the chain's `gloverlaycompositor` (named `pointer`, see [`Encoder::prepare`])
/// draw the pointer, if there is one.
///
/// It only draws when it's negotiated into a conversion: the overlay meta's caps feature
/// on its input and not on its output. Otherwise, as here, where the elements before it
/// can't carry that feature, it passes everything through, meta and all, for something
/// downstream that never draws it. So passthrough is turned off whenever caps settle
/// (setting caps turns it back on). Frames without a pointer still pass straight through.
pub(crate) fn draw_pointer(pipeline: &gst::Bin) {
    let Some(element) = pipeline.by_name("pointer") else {
        return;
    };
    let Some(pad) = element.static_pad("src") else {
        return;
    };
    let Ok(transform) = element.downcast::<gst_base::BaseTransform>() else {
        return;
    };
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(event)) = &info.data
            && event.type_() == gst::EventType::Caps
        {
            gst_base::prelude::BaseTransformExt::set_passthrough(&transform, false);
        }
        gst::PadProbeReturn::Ok
    });
}

/// A bitrate for encoders without constant quality: a bits-per-pixel budget.
fn bits_per_second(quality: Quality, fps: u32, (width, height): (u32, u32)) -> u32 {
    let bpp = match quality {
        Quality::Low => 0.04,
        Quality::Medium => 0.07,
        Quality::High => 0.1,
        Quality::Lossless => 0.2,
    };
    (width as f64 * height as f64 * fps as f64 * bpp).min(u32::MAX as f64) as u32
}

fn enum_has(element: &gst::Element, property: &str, nick: &str) -> bool {
    element
        .find_property(property)
        .and_then(|p| p.downcast::<gst::glib::ParamSpecEnum>().ok())
        .is_some_and(|p| p.enum_class().value_by_nick(nick).is_some())
}

/// Every H.264 encoder in the registry that we know how to drive, with each way frames
/// can reach it.
fn discover() -> Vec<Encoder> {
    static FOUND: OnceLock<Vec<Encoder>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let factories = gst::ElementFactory::factories_with_type(
                gst::ElementFactoryType::ENCODER | gst::ElementFactoryType::MEDIA_VIDEO,
                gst::Rank::NONE,
            );
            let names: HashSet<String> = factories.iter().map(|f| f.name().to_string()).collect();
            let mut found = Vec::new();
            for name in &names {
                let Some(family) = family(name, &names) else {
                    continue;
                };
                let device = match &family {
                    Family::Va { .. } => va_device(name),
                    _ => None,
                };
                let chains: &[Chain] = match family {
                    Family::Va { .. } => &[Chain::Va],
                    Family::Nvenc => &[Chain::Gl, Chain::Cpu],
                    _ => &[Chain::Cpu],
                };
                for &chain in chains {
                    found.push(Encoder {
                        factory: name.clone(),
                        family: family.clone(),
                        chain,
                        device: device.clone(),
                    });
                }
            }
            found.sort_by(|a, b| a.factory.cmp(&b.factory));
            found
        })
        .clone()
}

/// The family an encoder element belongs to, if we know how to drive it.
fn family(name: &str, all: &HashSet<String>) -> Option<Family> {
    match name {
        "x264enc" => return Some(Family::X264),
        "openh264enc" => return Some(Family::OpenH264),
        "vaapih264enc" => return Some(Family::Vaapi),
        _ => {}
    }
    // va: vah264enc, vah264lpenc (low power), varenderD129h264enc for another GPU.
    if let Some(prefix) = name
        .strip_suffix("h264enc")
        .or_else(|| name.strip_suffix("h264lpenc"))
        && prefix.starts_with("va")
        && !prefix.starts_with("vaapi")
    {
        return Some(Family::Va {
            prefix: prefix.to_string(),
        });
    }
    // NVENC: nvh264enc, nvcudah264enc, nvh264device1enc. On 1.22–1.24 nvh264enc is the
    // old implementation and nvcudah264enc the new one; take the new one where both are.
    // nvautogpuh264enc picks its GPU from CUDA input, which we don't give it. Jetson's
    // nvv4l2h264enc takes its own memory type.
    if name.starts_with("nv") && name.contains("h264") && name.ends_with("enc") {
        if name.starts_with("nvautogpu") || name.starts_with("nvv4l2") {
            return None;
        }
        if name == "nvh264enc" && all.contains("nvcudah264enc") {
            return None;
        }
        return Some(Family::Nvenc);
    }
    if name.starts_with("v4l2") && name.ends_with("h264enc") {
        return Some(Family::V4l2);
    }
    None
}

/// The GPU a `va` element works on.
fn va_device(factory: &str) -> Option<GpuDevice> {
    let element = gst::ElementFactory::make(factory).build().ok()?;
    let path: String = element
        .find_property("device-path")
        .map(|_| element.property("device-path"))?;
    GpuDevice::from_node(std::path::Path::new(&path))
}

/// The DMA-BUF formats (fourcc, modifier) `factory` imports, from its sink caps once it
/// has opened its device. Linear is written without a modifier.
fn importable(factory: &str) -> HashSet<(u32, u64)> {
    type Formats = HashSet<(u32, u64)>;
    static CACHE: OnceLock<Mutex<HashMap<String, Formats>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(found) = cache.lock().unwrap().get(factory) {
        return found.clone();
    }
    let mut found = HashSet::new();
    if let Ok(element) = gst::ElementFactory::make(factory).build()
        && element.set_state(gst::State::Ready).is_ok()
        && let Some(pad) = element.static_pad("sink")
    {
        let caps = pad.query_caps(None);
        for (s, features) in caps.iter_with_features() {
            if !features.contains("memory:DMABuf") {
                continue;
            }
            let Ok(value) = s.value("drm-format") else {
                continue;
            };
            let strings: Vec<String> = match (value.get::<String>(), value.get::<gst::List>()) {
                (Ok(one), _) => vec![one],
                (_, Ok(list)) => list.iter().filter_map(|v| v.get::<String>().ok()).collect(),
                _ => Vec::new(),
            };
            found.extend(strings.iter().filter_map(|s| parse_drm_format(s)));
        }
        let _ = element.set_state(gst::State::Null);
    }
    tracing::debug!(
        factory,
        formats = found.len(),
        "GPU buffer formats it imports"
    );
    cache
        .lock()
        .unwrap()
        .insert(factory.to_string(), found.clone());
    found
}

/// `XR24` (linear) or `XR24:0x0100000000000001`.
fn parse_drm_format(s: &str) -> Option<(u32, u64)> {
    let (code, modifier) = match s.split_once(':') {
        Some((code, m)) => (
            code,
            u64::from_str_radix(m.trim_start_matches("0x"), 16).ok()?,
        ),
        None => (s, MODIFIER_LINEAR),
    };
    let bytes: [u8; 4] = code.as_bytes().try_into().ok()?;
    Some((fourcc(&bytes), modifier))
}

/// The caps value for a GPU buffer format, as GStreamer writes it: linear bare.
pub(crate) fn drm_format_string(code: u32, modifier: u64) -> String {
    let name = fourcc_name(code);
    if modifier == MODIFIER_LINEAR {
        name
    } else {
        format!("{name}:0x{modifier:016x}")
    }
}

/// Whether a pipeline plays to its end without an error.
fn runs(pipeline: &gst::Element) -> bool {
    let ok = pipeline.set_state(gst::State::Playing).is_ok()
        && pipeline.bus().is_some_and(|bus| {
            let msg = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(Duration::from_secs(5).as_millis() as u64),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
            matches!(
                msg.as_ref().map(|m| m.view()),
                Some(gst::MessageView::Eos(_))
            )
        });
    let _ = pipeline.set_state(gst::State::Null);
    ok
}

/// The first available AAC encoder, else Opus (which MP4 also carries).
pub(crate) fn audio_encoder() -> Option<&'static str> {
    [
        ("avenc_aac", "avenc_aac bitrate=192000"),
        ("fdkaacenc", "fdkaacenc bitrate=192000"),
        ("voaacenc", "voaacenc bitrate=192000"),
        ("opusenc", "opusenc bitrate=128000"),
    ]
    .into_iter()
    .find(|(factory, _)| gst::ElementFactory::find(factory).is_some())
    .map(|(_, desc)| desc)
}

#[cfg(test)]
mod tests {
    use gst_video::prelude::*;

    use super::*;

    fn names(list: &[&str]) -> HashSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn families_by_name() {
        let all = names(&[
            "vah264enc",
            "varenderD129h264lpenc",
            "nvh264enc",
            "nvcudah264enc",
            "nvh264device1enc",
        ]);
        assert_eq!(
            family("vah264enc", &all),
            Some(Family::Va {
                prefix: "va".into()
            })
        );
        assert_eq!(
            family("varenderD129h264lpenc", &all),
            Some(Family::Va {
                prefix: "varenderD129".into()
            })
        );
        assert_eq!(family("vaapih264enc", &all), Some(Family::Vaapi));
        // The old nvh264enc gives way to the new one next to it (1.22–1.24)…
        assert_eq!(family("nvh264enc", &all), None);
        assert_eq!(family("nvcudah264enc", &all), Some(Family::Nvenc));
        assert_eq!(family("nvh264device1enc", &all), Some(Family::Nvenc));
        // …and is the new one where it's alone (1.26+).
        assert_eq!(
            family("nvh264enc", &names(&["nvh264enc"])),
            Some(Family::Nvenc)
        );
        assert_eq!(family("nvautogpuh264enc", &all), None);
        assert_eq!(family("v4l2h264enc", &all), Some(Family::V4l2));
        assert_eq!(family("vah265enc", &all), None);
    }

    #[test]
    fn drm_format_strings() {
        assert_eq!(
            parse_drm_format("XR24"),
            Some((fourcc(b"XR24"), MODIFIER_LINEAR))
        );
        assert_eq!(
            parse_drm_format("AR24:0x020000000056bb03"),
            Some((fourcc(b"AR24"), 0x020000000056bb03))
        );
        assert_eq!(drm_format_string(fourcc(b"XR24"), 0), "XR24");
        assert_eq!(
            drm_format_string(fourcc(b"XR24"), 0x0300000000606010),
            "XR24:0x0300000000606010"
        );
    }

    fn gpu(render: &str, vendor: u16) -> GpuDevice {
        GpuDevice {
            dev: 0,
            render_node: Some(render.into()),
            vendor: Some(vendor),
            driver: None,
            bus: None,
        }
    }

    #[test]
    fn the_frames_gpu_comes_first() {
        let amd = gpu("/dev/dri/renderD129", 0x1002);
        let nvidia = gpu("/dev/dri/renderD128", VENDOR_NVIDIA);
        let va = Encoder {
            factory: "varenderD129h264enc".into(),
            family: Family::Va {
                prefix: "varenderD129".into(),
            },
            chain: Chain::Va,
            device: Some(amd.clone()),
        };
        let nvenc = Encoder {
            factory: "nvh264enc".into(),
            family: Family::Nvenc,
            chain: Chain::Gl,
            device: None,
        };
        let x264 = Encoder {
            factory: "x264enc".into(),
            family: Family::X264,
            chain: Chain::Cpu,
            device: None,
        };
        let mut list = vec![x264.clone(), va.clone(), nvenc.clone()];
        list.sort_by_key(|e| e.tier(Some(&nvidia)));
        assert_eq!(list, [nvenc.clone(), va.clone(), x264.clone()]);
        list.sort_by_key(|e| e.tier(Some(&amd)));
        assert_eq!(list, [va, nvenc, x264]);
    }

    /// Whether `encoder`'s chain shows only the part of a frame its crop meta names: a
    /// frame red on the left and blue on the right, cropped to the right, should come
    /// out blue. `None` if the chain can't run here.
    fn chain_crops(encoder: &Encoder) -> Option<bool> {
        let (width, height) = (64u32, 32u32);
        let desc = format!(
            "appsrc name=src format=time caps=video/x-raw,format=BGRx,width={width},height={height},framerate=30/1 \
             ! {} ! appsink name=out sync=false",
            encoder.prepare((16, 16), false)
        );
        let pipeline = gst::parse::launch(&desc)
            .ok()?
            .downcast::<gst::Pipeline>()
            .ok()?;
        let src = pipeline
            .by_name("src")?
            .downcast::<gst_app::AppSrc>()
            .ok()?;
        let out = pipeline
            .by_name("out")?
            .downcast::<gst_app::AppSink>()
            .ok()?;
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..height {
            for x in 0..width {
                // BGRx: red, then blue.
                pixels.extend(if x < width / 2 {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                });
            }
        }
        let mut buffer = gst::Buffer::from_mut_slice(pixels);
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(gst::ClockTime::ZERO);
            gst_video::VideoCropMeta::add(buffer, (width / 2, 0, width / 2, height));
        }
        pipeline.set_state(gst::State::Playing).ok()?;
        let sample = src
            .push_buffer(buffer)
            .ok()
            .and_then(|_| src.end_of_stream().ok())
            .and_then(|_| out.try_pull_sample(gst::ClockTime::from_seconds(5)));
        let blue = sample.and_then(|sample| {
            let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
            let frame =
                gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
            // A quarter of the way across, where the whole frame would be red: its Cb
            // is high for blue, low for red. NV12 interleaves Cb and Cr; I420 doesn't.
            let step = if info.format() == gst_video::VideoFormat::Nv12 {
                2
            } else {
                1
            };
            let stride = frame.plane_stride()[1] as usize;
            Some(frame.plane_data(1).ok()?[4 * stride + 2 * step] > 160)
        });
        let _ = pipeline.set_state(gst::State::Null);
        blue
    }

    /// GPU frames of a region come as whole buffers with a crop meta, and only chains
    /// that apply it may take them (`Chain::crops`). GL's elements ignore it, which
    /// scaled the whole screen into a region's video.
    #[test]
    fn chains_that_take_cropped_gpu_frames_crop_them() {
        gst::init().unwrap();
        for encoder in discover()
            .into_iter()
            .filter(|e| e.chain.crops() && e.works())
        {
            assert_eq!(
                chain_crops(&encoder),
                Some(true),
                "{} would scale whole frames into a region's video",
                encoder.name()
            );
        }
    }

    /// Whether GL runs here (it needs a display).
    fn gl_runs() -> bool {
        gst::parse::launch("videotestsrc num-buffers=1 ! glupload ! gldownload ! fakesink")
            .is_ok_and(|p| runs(&p))
    }

    /// The luma at `(x, y)` of a white 64×32 frame with an opaque red 8×8 pointer at
    /// (40, 8), sent through `encoder`'s chain for GPU frames with a pointer.
    fn drawn_luma(encoder: &Encoder, points: &[(usize, usize)]) -> Option<Vec<u8>> {
        let (width, height) = (64u32, 32u32);
        let desc = format!(
            "appsrc name=src format=time caps=video/x-raw,format=BGRx,width={width},height={height},framerate=30/1 \
             ! {} ! appsink name=out sync=false",
            encoder.prepare((width, height), true)
        );
        let pipeline = gst::parse::launch(&desc)
            .ok()?
            .downcast::<gst::Pipeline>()
            .ok()?;
        draw_pointer(pipeline.upcast_ref());
        let src = pipeline
            .by_name("src")?
            .downcast::<gst_app::AppSrc>()
            .ok()?;
        let out = pipeline
            .by_name("out")?
            .downcast::<gst_app::AppSink>()
            .ok()?;
        let mut buffer = gst::Buffer::from_mut_slice(vec![255u8; (width * height * 4) as usize]);
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(gst::ClockTime::ZERO);
            let mut red = gst::Buffer::from_mut_slice([0u8, 0, 255, 255].repeat(64));
            gst_video::VideoMeta::add(
                red.get_mut().unwrap(),
                gst_video::VideoFrameFlags::empty(),
                gst_video::VideoFormat::Bgra,
                8,
                8,
            )
            .unwrap();
            let rectangle = gst_video::VideoOverlayRectangle::new_raw(
                &red,
                40,
                8,
                8,
                8,
                gst_video::VideoOverlayFormatFlags::PREMULTIPLIED_ALPHA,
            );
            let composition = gst_video::VideoOverlayComposition::new(Some(&rectangle)).unwrap();
            gst_video::VideoOverlayCompositionMeta::add(buffer, &composition);
        }
        pipeline.set_state(gst::State::Playing).ok()?;
        let sample = src
            .push_buffer(buffer)
            .ok()
            .and_then(|_| src.end_of_stream().ok())
            .and_then(|_| out.try_pull_sample(gst::ClockTime::from_seconds(5)));
        let luma = sample.and_then(|sample| {
            let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
            let frame =
                gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
            let stride = frame.plane_stride()[0] as usize;
            let y = frame.plane_data(0).ok()?;
            Some(points.iter().map(|&(px, py)| y[py * stride + px]).collect())
        });
        let _ = pipeline.set_state(gst::State::Null);
        luma
    }

    /// A window's GPU frames carry the pointer as an overlay composition, which the GPU
    /// chains draw (GL, and VA-API through GL): red where it is, white elsewhere.
    #[test]
    fn gpu_chains_draw_the_pointer() {
        gst::init().unwrap();
        if !gl_runs() {
            eprintln!("skipped: GL doesn't run here (no display)");
            return;
        }
        let gl = Encoder {
            factory: "x264enc".into(),
            family: Family::X264,
            chain: Chain::Gl,
            device: None,
        };
        let chains = std::iter::once(gl).chain(
            discover()
                .into_iter()
                .filter(|e| e.chain == Chain::Va && e.works()),
        );
        for encoder in chains {
            let luma = drawn_luma(&encoder, &[(44, 12), (10, 10)])
                .unwrap_or_else(|| panic!("{} can't draw the pointer", encoder.name()));
            // Red is luma 81, white 235 (limited range).
            assert!(
                luma[0] < 120 && luma[1] > 200,
                "{}: {luma:?}",
                encoder.name()
            );
        }
    }

    #[test]
    fn the_test_encode_fits_every_encoder() {
        gst::init().unwrap();
        for encoder in discover() {
            assert!(
                encoder.fits(PROBE),
                "{} can't take the test encode's size",
                encoder.factory
            );
        }
    }

    #[test]
    fn va_api_size_limits_are_read() {
        gst::init().unwrap();
        if let Some(va) = discover().into_iter().find(|e| e.factory == "vah264enc") {
            assert!(va.fits((1920, 1080)));
            assert!(!va.fits((100, 300)));
            assert!(!va.fits((5120, 1440)));
        }
    }
}

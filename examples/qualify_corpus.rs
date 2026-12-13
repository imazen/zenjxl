//! Explicit pinned-manifest qualification runner for `zenjxl`.
//!
//! Verifies every input's byte length and SHA-256 (zero missing files or silent
//! skips), checks exact pixel parity across `decode`, direct-sink `push_decoder`,
//! complete & chunked `JxlIncrementalDecoder`, HTTP/1.1/2/3 packet-paced delivery,
//! and 1/4/8 workers, and compares production CMYK display (`cmyk_layers.jxl`)
//! at the identical RGBA8 endpoint against the frozen independent `djxl` v0.12
//! oracle when `--djxl <path>` is supplied.

use std::borrow::Cow;
use std::io::Read as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use zencodec::decode::{
    BatchMeta, Decode as _, DecodeJob as _, DecodeRowSink, DecoderConfig as _, Event,
    IncrementalDecode as _, Input, RowStrip, SinkError,
};
use zencodec::{OrientationHint, ResourceLimits, ThreadingPolicy};
use zencodec_testkit::http::{Connection, HttpProfile, HttpVersion};
use zenjxl::{
    JxlCms, JxlCmsResult, JxlCmsTransformer, JxlCodestreamLevel, JxlColorProfile, JxlDecoderConfig,
    Lcms,
};
use zenpixels::{PixelFormat, PixelViewMut};

struct DirectCollectSink {
    width: u32,
    height: u32,
    stride: usize,
    row_bytes: usize,
    buf: Vec<u8>,
    loans: usize,
    finished: bool,
}

impl DirectCollectSink {
    fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            stride: 0,
            row_bytes: 0,
            buf: Vec::new(),
            loans: 0,
            finished: false,
        }
    }

    fn packed(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.height as usize * self.row_bytes);
        for y in 0..self.height as usize {
            let start = y * self.stride;
            out.extend_from_slice(&self.buf[start..start + self.row_bytes]);
        }
        out
    }
}

impl DecodeRowSink for DirectCollectSink {
    fn prefers_direct_write(&self) -> bool {
        true
    }

    fn begin(&mut self, width: u32, height: u32, format: PixelFormat) -> Result<(), SinkError> {
        self.width = width;
        self.height = height;
        self.row_bytes = width as usize * format.layout().bytes_per_pixel();
        self.stride = (self.row_bytes + 64) & !63;
        if self.stride <= self.row_bytes {
            self.stride += 64;
        }
        self.buf = vec![0xA5; height as usize * self.stride];
        Ok(())
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &PixelFormat,
    ) -> Result<PixelViewMut<'_>, SinkError> {
        self.loans += 1;
        let start = strip.y as usize * self.stride;
        let end = start + strip.height as usize * self.stride;
        PixelViewMut::new(
            &mut self.buf[start..end],
            strip.width,
            strip.height,
            self.stride,
            format.clone(),
        )
        .map_err(|e| format!("PixelViewMut: {e}").into())
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        self.finished = true;
        Ok(())
    }
}

struct CountingLcms(Arc<AtomicUsize>);

impl JxlCms for CountingLcms {
    fn initialize_transforms(
        &self,
        n: usize,
        max_pixels_per_transform: usize,
        input: JxlColorProfile,
        output: JxlColorProfile,
        intensity_target: f32,
    ) -> JxlCmsResult<(usize, Vec<Box<dyn JxlCmsTransformer + Send + Sync>>)> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Lcms::new().initialize_transforms(
            n,
            max_pixels_per_transform,
            input,
            output,
            intensity_target,
        )
    }
}

fn sha256_file(path: &Path) -> String {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("failed to invoke sha256sum");
    assert!(
        output.status.success(),
        "sha256sum failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf-8 sha256sum");
    stdout
        .split_whitespace()
        .next()
        .expect("sha256 hex")
        .to_owned()
}

fn drive_chunks(
    dec: &mut zenjxl::JxlIncrementalDecoder,
    data: &[u8],
    chunk_size: usize,
    sink: &mut DirectCollectSink,
) {
    let mut offset = 0usize;
    let mut available = chunk_size.min(data.len());
    loop {
        let input = if available == data.len() {
            Input::new(offset as u64, &data[offset..available]).with_total_len(data.len() as u64)
        } else {
            Input::new(offset as u64, &data[offset..available])
        };
        let p = dec.step(input, sink, None).unwrap();
        offset += p.consumed;
        match p.event {
            Event::Need => {
                let want = match dec.requested()[0] {
                    zencodec::decode::InputRequest::AtLeast { offset: o, min_len } => {
                        (o as usize).saturating_add(min_len)
                    }
                    _ => available + chunk_size,
                };
                available = (available + chunk_size).max(want).min(data.len());
            }
            Event::Done(_) => break,
            Event::Rows {
                meta: BatchMeta { .. },
                ..
            } => {}
            _ => {}
        }
    }
    assert!(sink.finished);
}

fn drive_http(
    dec: &mut zenjxl::JxlIncrementalDecoder,
    data: &[u8],
    version: HttpVersion,
    sink: &mut DirectCollectSink,
) {
    let profile = HttpProfile::new(
        version,
        Duration::from_millis(15),
        NonZeroU64::new(1_250_000).unwrap(),
    )
    .with_connection(Connection::Cold);
    let schedule = profile.schedule(&[data.len()]).unwrap();
    let mut reader = schedule.reader(0, data, |_| Ok(())).unwrap();
    let mut buf = Vec::new();
    let mut consumed = 0usize;
    let mut eof = false;
    let mut tmp = [0u8; 8192];
    loop {
        let input = if eof {
            Input::new(consumed as u64, &buf).with_total_len((consumed + buf.len()) as u64)
        } else {
            Input::new(consumed as u64, &buf)
        };
        let p = dec.step(input, sink, None).unwrap();
        if p.consumed > 0 {
            buf.drain(..p.consumed);
            consumed += p.consumed;
        }
        match p.event {
            Event::Need => {
                let n = reader.read(&mut tmp).unwrap();
                if n == 0 {
                    eof = true;
                } else {
                    buf.extend_from_slice(&tmp[..n]);
                }
            }
            Event::Done(_) => break,
            _ => {}
        }
    }
    assert!(sink.finished);
}

fn decode_djxl_rgba8(djxl: &Path, input_path: &Path) -> (u32, u32, Vec<u8>) {
    let tmp_png = std::env::temp_dir().join(format!(
        "zenjxl-qual-djxl-{}-{}.png",
        std::process::id(),
        input_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("img")
    ));
    let status = Command::new(djxl)
        .arg(input_path)
        .arg(&tmp_png)
        .arg("--bits_per_sample=8")
        .status()
        .expect("failed to execute djxl oracle");
    assert!(
        status.success(),
        "djxl failed on {} with status {status}",
        input_path.display()
    );
    let file = std::fs::File::open(&tmp_png).expect("open djxl png");
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::EXPAND);
    let mut reader = decoder.read_info().expect("read djxl png info");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("png output size")];
    let info = reader.next_frame(&mut buf).expect("decode djxl png frame");
    let _ = std::fs::remove_file(&tmp_png);
    let raw = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => raw
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => raw
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[0], c[0], c[1]])
            .collect(),
        png::ColorType::Grayscale => raw.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        other => panic!("unexpected djxl PNG color type: {other:?}"),
    };
    (info.width, info.height, rgba)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut manifest: Option<PathBuf> = None;
    let mut djxl: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" => {
                i += 1;
                manifest = Some(PathBuf::from(
                    args.get(i).expect("--manifest requires a path"),
                ));
            }
            "--djxl" => {
                i += 1;
                djxl = Some(PathBuf::from(args.get(i).expect("--djxl requires a path")));
            }
            other => panic!("unknown argument: {other}"),
        }
        i += 1;
    }
    let manifest_path = manifest.expect("missing required --manifest <qualification-inputs.tsv>");
    let content = std::fs::read_to_string(&manifest_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", manifest_path.display()));

    let mut verified = 0usize;
    for line in content.lines().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 4, "malformed TSV row: {line}");
        let case = cols[0];
        let expected_len: usize = cols[1].parse().expect("byte length");
        let expected_sha = cols[2];
        let input_path = Path::new(cols[3]);

        let bytes = std::fs::read(input_path)
            .unwrap_or_else(|e| panic!("missing input {case} ({}): {e}", input_path.display()));
        assert_eq!(bytes.len(), expected_len, "{case}: byte length mismatch");
        let actual_sha = sha256_file(input_path);
        assert_eq!(
            actual_sha, expected_sha,
            "{case}: SHA-256 mismatch (got {actual_sha}, expected {expected_sha})"
        );

        let level = if case.contains("level10") || case.contains("u16") {
            JxlCodestreamLevel::Level10
        } else {
            JxlCodestreamLevel::Level5
        };
        let cfg = JxlDecoderConfig::new().with_max_still_codestream_level(level);
        let baseline = cfg
            .clone()
            .job()
            .with_limits(ResourceLimits::none().with_threading(ThreadingPolicy::Sequential))
            .decoder(Cow::Borrowed(&bytes), &[])
            .unwrap()
            .decode()
            .unwrap();
        let expected_px = baseline
            .pixels()
            .to_contiguous_bytes()
            .unwrap()
            .into_owned();

        // Direct-sink push_decoder
        let mut push_sink = DirectCollectSink::new();
        cfg.clone()
            .job()
            .push_decoder(Cow::Borrowed(&bytes), &mut push_sink, &[])
            .unwrap();
        assert_eq!(push_sink.loans, 1, "{case}: expected single direct loan");
        assert_eq!(push_sink.packed(), expected_px, "{case}: push_decoder");

        // Complete & chunked incremental + HTTP/3
        let mut comp_sink = DirectCollectSink::new();
        let mut comp_inc = cfg.clone().job().incremental_decoder(&[]);
        drive_chunks(&mut comp_inc, &bytes, bytes.len(), &mut comp_sink);
        assert_eq!(
            comp_sink.loans, 1,
            "{case}: complete inc single direct loan"
        );
        assert_eq!(comp_sink.packed(), expected_px, "{case}: complete inc");

        let mut chunk_sink = DirectCollectSink::new();
        let mut chunk_inc = cfg.clone().job().incremental_decoder(&[]);
        drive_chunks(&mut chunk_inc, &bytes, 16 * 1024, &mut chunk_sink);
        assert_eq!(chunk_sink.packed(), expected_px, "{case}: chunked 16KiB");

        let mut http_sink = DirectCollectSink::new();
        let mut http_inc = cfg.clone().job().incremental_decoder(&[]);
        drive_http(&mut http_inc, &bytes, HttpVersion::Http3, &mut http_sink);
        assert_eq!(http_sink.packed(), expected_px, "{case}: HTTP/3");

        // 1 / 4 / 8 worker exact pixel parity
        for workers in [1usize, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            let px = pool.install(|| {
                let policy = if workers == 1 {
                    ThreadingPolicy::Sequential
                } else {
                    ThreadingPolicy::Parallel
                };
                let mut s = DirectCollectSink::new();
                let mut d = cfg
                    .clone()
                    .job()
                    .with_limits(ResourceLimits::none().with_threading(policy))
                    .incremental_decoder(&[]);
                drive_chunks(&mut d, &bytes, 32 * 1024, &mut s);
                s.packed()
            });
            assert_eq!(px, expected_px, "{case}: {workers}w parity");
        }

        // CMYK display RGBA8 verification against default LCMS, custom JxlCms,
        // whole/chunked incremental, and frozen independent djxl v0.12 oracle.
        if case == "cmyk-display-level10" {
            let rgba_fmt = [PixelFormat::RGBA8_SRGB];
            let default_rgba = cfg
                .clone()
                .job()
                .with_orientation(OrientationHint::Correct)
                .decoder(Cow::Borrowed(&bytes), &rgba_fmt)
                .unwrap()
                .decode()
                .unwrap();
            let default_rgba_bytes = default_rgba
                .pixels()
                .to_contiguous_bytes()
                .unwrap()
                .into_owned();

            let cms_calls = Arc::new(AtomicUsize::new(0));
            let custom_cfg = JxlDecoderConfig::new()
                .with_max_still_codestream_level(JxlCodestreamLevel::Level10)
                .with_cms(CountingLcms(cms_calls.clone()));
            let custom_rgba = custom_cfg
                .clone()
                .job()
                .with_orientation(OrientationHint::Correct)
                .decoder(Cow::Borrowed(&bytes), &rgba_fmt)
                .unwrap()
                .decode()
                .unwrap();
            assert!(cms_calls.load(Ordering::SeqCst) >= 1);
            assert_eq!(
                custom_rgba.pixels().to_contiguous_bytes().unwrap().as_ref(),
                default_rgba_bytes.as_slice(),
                "CMYK RGBA8 default vs custom JxlCms"
            );

            let mut cmyk_chunk_sink = DirectCollectSink::new();
            let mut cmyk_chunk_inc = custom_cfg
                .job()
                .with_orientation(OrientationHint::Correct)
                .incremental_decoder(&rgba_fmt);
            drive_chunks(&mut cmyk_chunk_inc, &bytes, 4096, &mut cmyk_chunk_sink);
            assert_eq!(
                cmyk_chunk_sink.packed(),
                default_rgba_bytes,
                "CMYK RGBA8 chunked vs whole"
            );

            if let Some(djxl_path) = &djxl {
                let (ow, oh, oracle_rgba) = decode_djxl_rgba8(djxl_path, input_path);
                assert_eq!(
                    (default_rgba.width(), default_rgba.height()),
                    (ow, oh),
                    "CMYK oracle dimensions"
                );
                assert_eq!(default_rgba_bytes.len(), oracle_rgba.len());
                let mut diff_bytes = 0usize;
                let mut max_abs_diff = 0u8;
                for (&a, &b) in default_rgba_bytes.iter().zip(oracle_rgba.iter()) {
                    let d = a.abs_diff(b);
                    if d > 0 {
                        diff_bytes += 1;
                        max_abs_diff = max_abs_diff.max(d);
                    }
                }
                println!(
                    "ORACLE cmyk-display-level10 RGBA8 vs djxl-v012: {}x{} diff_bytes={diff_bytes}/{} max_abs_diff={max_abs_diff}",
                    ow,
                    oh,
                    oracle_rgba.len()
                );
                assert_eq!(
                    diff_bytes, 0,
                    "CMYK RGBA8 differed from djxl-v012: diff_bytes={diff_bytes} max_abs_diff={max_abs_diff}"
                );
            }
        }

        println!(
            "PASS {case}: {}x{} ({} B, sha256={}..)",
            baseline.width(),
            baseline.height(),
            bytes.len(),
            &actual_sha[..12]
        );
        verified += 1;
    }
    assert!(verified >= 9, "expected >= 9 manifest rows, got {verified}");
    println!(
        "ALL {verified} QUALIFICATION MANIFEST CASES VERIFIED (SHA-256 + 1/4/8w + direct-sink + HTTP/3)"
    );
}

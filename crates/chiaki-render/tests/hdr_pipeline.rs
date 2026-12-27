// SPDX-License-Identifier: AGPL-3.0-only
//! Decoder → D3D11 texture → shader, checked against known colours.
//!
//! The clips (16 frames, 1920x1080) have a top band whose luma identifies the
//! frame, eight flat colour columns, and a bottom band that would be replaced
//! by decoder padding if the visible size were ignored.

use chiaki_core::Codec;
use chiaki_media::decoder::{Decoder, DecoderOpts, FrameFormat, FrameMemory, HwBackend};
use chiaki_render::gpu_sink::sys::{self, D3d11, DrawSource, Nv12Texture, Shaders, ZoomMode};
use chiaki_render::nv12::pq_encode;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const W: u32 = 1920;
const H: u32 = 1080;
/// (Y, Cb, Cr) of the columns, 10-bit limited range.
const COLUMNS: [(f64, f64, f64); 8] = [
    (64., 512., 512.),  // black
    (723., 512., 512.), // 1000 nits
    (572., 512., 512.), // 203 nits
    (940., 512., 512.), // 10000 nits
    (400., 400., 700.),
    (500., 350., 450.),
    (300., 700., 480.),
    (650., 560., 600.),
];

/// Splits an Annex B stream at its access unit delimiters (NAL type 35).
fn access_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> = (0..data.len().saturating_sub(5))
        .filter(|&i| data[i..i + 3] == [0, 0, 1] && (data[i + 3] >> 1) & 0x3f == 35)
        .map(|i| if i > 0 && data[i - 1] == 0 { i - 1 } else { i })
        .collect();
    starts.push(data.len());
    starts.windows(2).map(|w| &data[w[0]..w[1]]).collect()
}

struct Gpu {
    d3d: D3d11,
    shaders: Shaders,
}

impl Gpu {
    fn new() -> Gpu {
        let hwnd = sys::create_window(64, 64).expect("window");
        unsafe { sys::hide_window(hwnd) };
        let d3d = sys::create_device_and_swapchain(hwnd, 64, 64).expect("device");
        let shaders = sys::create_shaders(&d3d.device).expect("shaders");
        Gpu { d3d, shaders }
    }

    fn texture(&self, format: DXGI_FORMAT, staging: bool) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: W,
            Height: H,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
            BindFlags: if staging { 0 } else { D3D11_BIND_RENDER_TARGET.0 as u32 },
            CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
            MiscFlags: 0,
        };
        let mut t = None;
        unsafe { self.d3d.device.CreateTexture2D(&desc, None, Some(&mut t)).unwrap() };
        t.unwrap()
    }

    /// Draws `tex` offscreen; returns a sampler giving (r, g, b) as integers.
    fn render(&self, tex: &Nv12Texture, hdr: bool) -> impl Fn(u32, u32) -> [f64; 3] {
        let format =
            if hdr { DXGI_FORMAT_R10G10B10A2_UNORM } else { DXGI_FORMAT_R8G8B8A8_UNORM };
        let target = self.texture(format, false);
        let staging = self.texture(format, true);
        let mut pixels = vec![0u32; (W * H) as usize];
        unsafe {
            let mut rtv = None;
            self.d3d.device.CreateRenderTargetView(&target, None, Some(&mut rtv)).unwrap();
            let source = if tex.ten_bit {
                DrawSource::P010 { y: &tex.srv_y, uv: &tex.srv_uv, full_range: false }
            } else {
                DrawSource::Nv12(&tex.srv_y, &tex.srv_uv)
            };
            let rtv = rtv.unwrap();
            sys::draw(&self.d3d, &self.shaders, &rtv, (W, H), hdr, source, (W, H), ZoomMode::Fit, 0.0);
            self.d3d.context.CopyResource(&staging, &target);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.d3d.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
            for y in 0..H as usize {
                let row = map.pData.cast::<u8>().add(y * map.RowPitch as usize).cast::<u32>();
                let dst = &mut pixels[y * W as usize..][..W as usize];
                dst.copy_from_slice(std::slice::from_raw_parts(row, W as usize));
            }
            self.d3d.context.Unmap(&staging, 0);
        }
        let (bits, mask) = if hdr { (10, 1023) } else { (8, 255) };
        move |x, y| {
            let p = pixels[(y * W + x) as usize];
            [0, 1, 2].map(|c| f64::from((p >> (c * bits)) & mask))
        }
    }
}

fn near(got: [f64; 3], want: [f64; 3], tol: f64, what: &str) {
    assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() <= tol), "{what}: {got:?} != {want:?}");
}

fn hdr10_rgb(y: f64, cb: f64, cr: f64) -> [f64; 3] {
    let (y, cb, cr) = ((y - 64.) / 876., (cb - 512.) / 896., (cr - 512.) / 896.);
    [y + 1.4746 * cr, y - 0.16455 * cb - 0.57135 * cr, y + 1.8814 * cb]
        .map(|v| v.clamp(0., 1.) * 1023.)
}

fn check_ten_bit(gpu: &Gpu, tex: &Nv12Texture, frame: u32) {
    let px = gpu.render(tex, true);
    near(px(960, 32), hdr10_rgb(100. + f64::from(frame) * 50., 512., 512.), 3., "frame marker");
    for (i, (y, cb, cr)) in COLUMNS.into_iter().enumerate() {
        near(px(120 + 240 * i as u32, 540), hdr10_rgb(y, cb, cr), 3., &format!("column {i}"));
    }
    near(px(960, 1070), hdr10_rgb(800., 512., 512.), 3., "bottom band");

    // SDR monitor: anchors computed by hand from the documented curve.
    let px = gpu.render(tex, false);
    near(px(120, 540), [0.; 3], 1., "sdr black");
    near(px(360, 540), [255.; 3], 2., "sdr 1000 nits");
    near(px(600, 540), [233.; 3], 2., "sdr 203 nits");
    near(px(840, 540), [255.; 3], 1., "sdr 10000 nits");
}

fn run(clip: &[u8], codec: Codec, backend: HwBackend, check: impl Fn(&Gpu, &Nv12Texture, u32)) -> u32 {
    let gpu = Gpu::new();
    let mut opts = DecoderOpts::default();
    if backend == HwBackend::D3D11Va {
        opts.raw_hw_output = true;
        // FFmpeg releases both references when the decoder is dropped.
        opts.d3d11_device = gpu.d3d.device.clone().into_raw();
        opts.d3d11_device_context = gpu.d3d.context.clone().into_raw();
    }
    let mut decoder = Decoder::new_opts(codec, backend, 60, opts).expect("decoder");
    if backend != HwBackend::None && decoder.used_hw_backend() != Some(backend) {
        eprintln!("skipped: {backend:?} not available");
        return 16;
    }
    let (mut n, mut slices) = (0, std::collections::BTreeSet::new());
    for au in access_units(clip) {
        let Some(f) = decoder.decode_packet(au).expect("decode") else { continue };
        assert_eq!((f.width, f.height), (W, H));
        let ten_bit = f.format == FrameFormat::P010;
        assert_eq!(ten_bit, codec.is_hdr());
        let tex = sys::create_nv12_texture(&gpu.d3d.device, W, H, ten_bit).expect("texture");
        match f.memory {
            FrameMemory::D3d11Texture { texture, subresource } => unsafe {
                slices.insert(subresource);
                let src = ID3D11Texture2D::from_raw_borrowed(&texture).unwrap();
                sys::copy_d3d11_nv12(&gpu.d3d.context, src, subresource, &tex.texture, W, H);
            },
            FrameMemory::Cpu => unsafe {
                let (y, uv) = f.nv12_cpu_planes().unwrap();
                let (ys, uvs) = (f.planes[0].stride, f.planes[1].stride);
                sys::update_nv12(&gpu.d3d.context, &tex.texture, y, ys, uv, uvs, W, H).unwrap();
            },
            other => panic!("unexpected memory {other:?}"),
        }
        check(&gpu, &tex, n);
        n += 1;
    }
    if backend == HwBackend::D3D11Va {
        assert!(slices.len() > 1, "clip must exercise several array slices: {slices:?}");
    }
    n
}

const HDR_CLIP: &[u8] = include_bytes!("data/main10_pq.h265");
const SDR_CLIP: &[u8] = include_bytes!("data/main8.h265");

#[test]
fn hdr_hardware_decode_to_screen_colours() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    assert_eq!(run(HDR_CLIP, Codec::H265Hdr, HwBackend::D3D11Va, check_ten_bit), 16);
}

#[test]
fn hdr_software_decode_to_screen_colours() {
    assert_eq!(run(HDR_CLIP, Codec::H265Hdr, HwBackend::None, check_ten_bit), 16);
}

/// 8 bit: right frame, right columns, no padding at the bottom.
#[test]
fn sdr_hardware_matches_software() {
    let check = |gpu: &Gpu, tex: &Nv12Texture, frame: u32| {
        let px = gpu.render(tex, false);
        let grey = |code10: f64| [(1.164383 * (code10 / 4. - 16.)).clamp(0., 255.); 3];
        near(px(960, 32), grey(100. + f64::from(frame) * 50.), 3., "frame marker");
        near(px(600, 540), grey(572.), 3., "grey column");
        near(px(960, 1070), grey(800.), 3., "bottom band");
    };
    assert_eq!(run(SDR_CLIP, Codec::H265, HwBackend::D3D11Va, check), 16);
    assert_eq!(run(SDR_CLIP, Codec::H265, HwBackend::None, check), 16);
}

/// On a monitor in HDR mode the swapchain must accept HDR10 and switch back.
#[test]
fn swapchain_switches_to_hdr10_and_back() {
    let hwnd = sys::create_window(64, 64).unwrap();
    let mut d3d = sys::create_device_and_swapchain(hwnd, 64, 64).unwrap();
    let hdr = sys::HdrProbe::default().is_hdr(hwnd);
    eprintln!("monitor in HDR mode: {hdr}");
    if hdr {
        sys::set_hdr_output(&mut d3d, true).expect("HDR10");
        assert!(d3d.hdr);
    }
    sys::set_hdr_output(&mut d3d, false).expect("SDR");
    assert!(!d3d.hdr);
}

#[test]
fn pq_reference_points() {
    // SMPTE ST 2084: 100, 203, 1000 and 10000 cd/m².
    for (nits, signal) in [(100., 0.5081), (203., 0.5807), (1000., 0.7518), (10_000., 1.0)] {
        assert!((pq_encode(nits) - signal).abs() < 1e-3, "{nits}");
    }
}

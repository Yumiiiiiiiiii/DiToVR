//! D3D11 transport for the Dashboard. All calls stay on the OpenVR worker.
use super::super::overlay_render::RgbaFrame;
use super::super::settings_page::HitRect;
use super::{OverlayTable, OverlayTexture, Session};
use std::{
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};
use windows::{
    core::Interface,
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
                ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
                D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, IDXGIFactory1,
            },
        },
    },
};

type OutputDevice = unsafe extern "system" fn(*mut u64, i32, *mut c_void);

#[derive(Default)]
struct AcquireRetry {
    pending: bool,
    attempts: u8,
    deadline: Option<Instant>,
}

impl AcquireRetry {
    fn initial(&mut self) {
        self.pending = true;
    }
    fn changed(&mut self, now: Instant) {
        self.pending = true;
        self.attempts = 0;
        self.deadline = Some(now + Duration::from_secs(2));
    }
    fn due(&self, now: Instant) -> bool {
        self.pending && self.deadline.is_none_or(|deadline| now >= deadline)
    }
    fn finished(&mut self, success: bool, now: Instant) {
        self.pending = false;
        if success {
            self.attempts = 0;
            self.deadline = None;
        } else {
            self.attempts += 1;
            if self.attempts < 5 {
                self.pending = true;
                self.deadline = Some(now + Duration::from_secs(2));
            }
        }
    }
}

pub(super) struct DashboardGpu {
    table: OverlayTable,
    handle: u64,
    native: *mut c_void,
    destination: Option<ID3D11Resource>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    initialized: bool,
    retry: AcquireRetry,
    width: u32,
    height: u32,
}

impl DashboardGpu {
    pub(super) fn new(
        session: &Session,
        table: OverlayTable,
        handle: u64,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        if table.set_texture.is_none() || table.clear_texture.is_none() {
            return Err("OpenVR texture functions unavailable".into());
        }
        let (system, error) = session.interface(c"FnTable:IVRSystem_026");
        if error != 0 || system.is_null() {
            return Err(format!("IVRSystem_026 unavailable ({error})"));
        }
        // SAFETY: IVRSystem_026 slot 9 is GetOutputDevice; the session owns the table.
        let output = unsafe { *system.cast::<*const c_void>().add(9) };
        if output.is_null() {
            return Err("GetOutputDevice unavailable".into());
        }
        let output: OutputDevice = unsafe { std::mem::transmute(output) };
        let mut luid = 0u64;
        unsafe { output(&mut luid, 0, ptr::null_mut()) };
        if luid == 0 {
            return Err("SteamVR returned an empty adapter LUID".into());
        }
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(|e| e.to_string())?;
        let mut index = 0;
        let adapter = loop {
            let candidate = unsafe { factory.EnumAdapters1(index) }
                .map_err(|e| format!("matching HMD adapter unavailable: {e}"))?;
            let desc = unsafe { candidate.GetDesc1() }.map_err(|e| e.to_string())?;
            let id = ((desc.AdapterLuid.HighPart as u32 as u64) << 32)
                | u64::from(desc.AdapterLuid.LowPart);
            if id == luid {
                break candidate;
            }
            index += 1;
        };
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| e.to_string())?;
        let device = device.ok_or("D3D11 device missing")?;
        let context = context.ok_or("D3D11 context missing")?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| e.to_string())?;
        Ok(Self {
            table,
            handle,
            native: ptr::null_mut(),
            destination: None,
            device,
            context,
            texture: texture.ok_or("D3D11 texture missing")?,
            initialized: false,
            retry: AcquireRetry::default(),
            width,
            height,
        })
    }

    fn release_native(&mut self) {
        self.destination = None;
        if !self.native.is_null() {
            if let Some(release) = self.table.release_native {
                let code = unsafe { release(self.handle, self.native) };
                if code != 0 {
                    eprintln!("ReleaseNativeOverlayHandle failed ({code})");
                }
            }
            self.native = ptr::null_mut();
        }
    }

    pub(super) fn after_poll(&mut self, shared_texture_changed: bool) {
        if shared_texture_changed && self.destination.is_some() {
            self.release_native();
            self.retry.changed(Instant::now());
        }
        let now = Instant::now();
        if self.retry.due(now) {
            // Drain the initial SetOverlayTexture event before acquiring the backing handle.
            self.acquire(self.width, self.height);
            self.retry.finished(self.destination.is_some(), now);
        }
    }

    fn submit(&self) -> Result<(), String> {
        let texture = OverlayTexture {
            handle: self.texture.as_raw(),
            kind: 0,
            color_space: 0,
        };
        let code = unsafe {
            (self.table.set_texture.expect("checked at construction"))(self.handle, &texture)
        };
        if code == 0 {
            Ok(())
        } else {
            Err(format!("SetOverlayTexture failed ({code})"))
        }
    }

    fn acquire(&mut self, width: u32, height: u32) {
        let (Some(get), Some(_)) = (self.table.get_texture, self.table.release_native) else {
            return;
        };
        let (mut w, mut h, mut format, mut api, mut color) = (0u32, 0u32, 0u32, 0i32, 0i32);
        let mut bounds = [0f32; 4];
        let code = unsafe {
            get(
                self.handle,
                &mut self.native,
                self.device.as_raw(),
                &mut w,
                &mut h,
                &mut format,
                &mut api,
                &mut color,
                bounds.as_mut_ptr().cast(),
            )
        };
        super::super::overlay_trace::log(|| {
            format!("GetOverlayTexture result={code} size={w}x{h} format={format} api={api} handle_present={}", !self.native.is_null())
        });
        if code != 0 || self.native.is_null() {
            self.release_native();
            return;
        }
        if w != width
            || h != height
            || api != 0
            || (format != DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32
                && format != DXGI_FORMAT_R8G8B8A8_UNORM_SRGB.0 as u32)
        {
            self.release_native();
            return;
        }
        // SAFETY: OpenVR returns an ID3D11ShaderResourceView for DirectX; the handle is borrowed.
        let view = unsafe { ID3D11ShaderResourceView::from_raw_borrowed(&self.native) };
        self.destination = view.and_then(|view| unsafe { view.GetResource().ok() });
        super::super::overlay_trace::log(|| {
            format!(
                "GetOverlayTexture backing_resource={}",
                self.destination.is_some()
            )
        });
        if self.destination.is_none() {
            self.release_native();
        }
    }

    pub(super) fn upload(
        &mut self,
        frame: &RgbaFrame,
        rects: &[HitRect],
    ) -> Result<(&'static str, u64), String> {
        transfer(self, frame.width(), frame.height(), frame.pixels(), rects)
    }
}

trait TransferOps {
    fn initialized(&self) -> bool;
    fn has_destination(&self) -> bool;
    fn update(&mut self, region: &D3D11_BOX, stride: u32, pixels: &[u8]);
    fn copy(&mut self, region: &D3D11_BOX);
    fn flush(&mut self) -> Result<(), String>;
    fn submit(&mut self) -> Result<(), String>;
    fn mark_initialized(&mut self);
}

fn transfer(
    ops: &mut impl TransferOps,
    width: u32,
    height: u32,
    pixels: &[u8],
    rects: &[HitRect],
) -> Result<(&'static str, u64), String> {
    let full = HitRect {
        x: 0.0,
        y: 0.0,
        width: width as f32,
        height: height as f32,
    };
    let initialized = ops.initialized();
    let copy = ops.has_destination();
    let rects = if !initialized || rects.is_empty() {
        std::slice::from_ref(&full)
    } else {
        rects
    };
    let mut bytes = 0;
    for rect in rects {
        let left = rect.x.floor().max(0.0) as u32;
        let top = rect.y.floor().max(0.0) as u32;
        let right = (rect.x + rect.width).ceil().clamp(0.0, width as f32) as u32;
        let bottom = (rect.y + rect.height).ceil().clamp(0.0, height as f32) as u32;
        if left >= right || top >= bottom {
            continue;
        }
        let region = D3D11_BOX {
            left,
            top,
            front: 0,
            right,
            bottom,
            back: 1,
        };
        let offset = ((top * width + left) * 4) as usize;
        ops.update(&region, width * 4, &pixels[offset..]);
        if copy {
            ops.copy(&region);
        }
        bytes += u64::from(right - left) * u64::from(bottom - top) * 4;
    }
    ops.flush()?;
    let mode = if copy {
        "d3d11-copy"
    } else {
        ops.submit()?;
        "d3d11-resubmit"
    };
    ops.mark_initialized();
    Ok((mode, bytes))
}

impl TransferOps for DashboardGpu {
    fn initialized(&self) -> bool {
        self.initialized
    }
    fn has_destination(&self) -> bool {
        self.destination.is_some()
    }
    fn update(&mut self, region: &D3D11_BOX, stride: u32, pixels: &[u8]) {
        unsafe {
            self.context.UpdateSubresource(
                &self.texture,
                0,
                Some(region),
                pixels.as_ptr().cast(),
                stride,
                0,
            )
        }
    }
    fn copy(&mut self, region: &D3D11_BOX) {
        if let Some(dst) = &self.destination {
            unsafe {
                self.context.CopySubresourceRegion(
                    dst,
                    0,
                    region.left,
                    region.top,
                    0,
                    &self.texture,
                    0,
                    Some(region),
                )
            }
        }
    }
    fn flush(&mut self) -> Result<(), String> {
        unsafe {
            self.context.Flush();
            self.device.GetDeviceRemovedReason()
        }
        .map_err(|error| format!("D3D11 device removed: {error}"))
    }
    fn submit(&mut self) -> Result<(), String> {
        DashboardGpu::submit(self)
    }
    fn mark_initialized(&mut self) {
        if !self.initialized {
            self.retry.initial();
        }
        self.initialized = true;
    }
}

impl Drop for DashboardGpu {
    fn drop(&mut self) {
        self.release_native();
        if self.initialized {
            if let Some(clear) = self.table.clear_texture {
                let code = unsafe { clear(self.handle) };
                if code != 0 {
                    eprintln!("ClearOverlayTexture failed ({code})");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        initialized: bool,
        destination: bool,
        acquire_success: bool,
        removed: bool,
        calls: Vec<String>,
    }

    impl TransferOps for Fake {
        fn initialized(&self) -> bool {
            self.initialized
        }
        fn has_destination(&self) -> bool {
            self.destination
        }
        fn update(&mut self, r: &D3D11_BOX, _: u32, _: &[u8]) {
            self.calls.push(format!(
                "update:{},{},{},{}",
                r.left, r.top, r.right, r.bottom
            ));
        }
        fn copy(&mut self, r: &D3D11_BOX) {
            self.calls.push(format!(
                "copy:{},{},{},{}",
                r.left, r.top, r.right, r.bottom
            ));
        }
        fn flush(&mut self) -> Result<(), String> {
            self.calls.push("flush".into());
            if self.removed {
                Err("device removed".into())
            } else {
                Ok(())
            }
        }
        fn submit(&mut self) -> Result<(), String> {
            self.calls.push("submit".into());
            Ok(())
        }
        fn mark_initialized(&mut self) {
            self.initialized = true;
        }
    }

    #[test]
    fn removed_device_fails_before_submitting_or_marking_frame_complete() {
        let mut fake = Fake {
            removed: true,
            ..Fake::default()
        };
        let error = transfer(&mut fake, 8, 8, &vec![0; 8 * 8 * 4], &[]).unwrap_err();
        assert_eq!(error, "device removed");
        assert_eq!(fake.calls, ["update:0,0,8,8", "flush"]);
        assert!(!fake.initialized);
    }

    #[test]
    fn shared_texture_reacquire_is_bounded_and_rearmed_on_change() {
        let mut retry = AcquireRetry::default();
        let start = Instant::now();
        retry.initial();
        assert!(retry.due(start));
        for n in 0..5 {
            let now = start + Duration::from_secs(n * 2);
            assert!(retry.due(now));
            retry.finished(false, now);
            assert!(!retry.due(now + Duration::from_secs(1)));
        }
        assert!(!retry.due(start + Duration::from_secs(100)));
        retry.changed(start + Duration::from_secs(100));
        assert!(!retry.due(start + Duration::from_secs(101)));
        assert!(retry.due(start + Duration::from_secs(102)));
        retry.finished(true, start + Duration::from_secs(102));
        assert!(!retry.due(start + Duration::from_secs(200)));
    }

    #[test]
    fn shared_transfer_submits_once_and_copies_only_changed_regions() {
        let mut fake = Fake {
            acquire_success: true,
            ..Fake::default()
        };
        let pixels = vec![0; 100 * 80 * 4];
        assert_eq!(
            transfer(&mut fake, 100, 80, &pixels, &[]).unwrap(),
            ("d3d11-resubmit", 32000)
        );
        assert_eq!(fake.calls, ["update:0,0,100,80", "flush", "submit"]);
        fake.destination = fake.acquire_success;
        fake.calls.clear();
        let dirty = [
            HitRect {
                x: 3.0,
                y: 5.0,
                width: 10.0,
                height: 7.0,
            },
            HitRect {
                x: 40.0,
                y: 50.0,
                width: 5.0,
                height: 6.0,
            },
        ];
        for _ in 0..100 {
            assert_eq!(
                transfer(&mut fake, 100, 80, &pixels, &dirty).unwrap(),
                ("d3d11-copy", 400)
            );
        }
        assert_eq!(
            fake.calls.iter().filter(|call| *call == "submit").count(),
            0
        );
        assert_eq!(
            fake.calls
                .iter()
                .filter(|call| call.starts_with("copy:"))
                .count(),
            200
        );
        assert_eq!(
            &fake.calls[..5],
            [
                "update:3,5,13,12",
                "copy:3,5,13,12",
                "update:40,50,45,56",
                "copy:40,50,45,56",
                "flush"
            ]
        );
    }

    #[test]
    fn unavailable_or_changed_shared_texture_resubmits() {
        let mut fake = Fake::default();
        let pixels = vec![0; 8 * 8 * 4];
        transfer(&mut fake, 8, 8, &pixels, &[]).unwrap();
        fake.calls.clear();
        let dirty = [HitRect {
            x: 1.0,
            y: 2.0,
            width: 3.0,
            height: 4.0,
        }];
        assert_eq!(
            transfer(&mut fake, 8, 8, &pixels, &dirty).unwrap(),
            ("d3d11-resubmit", 48)
        );
        assert_eq!(fake.calls, ["update:1,2,4,6", "flush", "submit"]);
        fake.destination = true;
        assert!(fake.has_destination());
        fake.destination = false; // VREvent_OverlaySharedTextureChanged releases it.
        fake.calls.clear();
        transfer(&mut fake, 8, 8, &pixels, &dirty).unwrap();
        assert_eq!(fake.calls, ["update:1,2,4,6", "flush", "submit"]);
    }
}

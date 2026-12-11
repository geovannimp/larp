use super::{Frame, HudlessSource, InputSignature, Presentation, dispatch_matrices};
use crate::reflex::{FrameEvent, Kind, XellFrame};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP};
use windows::core::Interface;

struct HiddenWindow(HWND);

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        // SAFETY: the test owns this window on its creating thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn render_target(size: [u32; 2], format: DXGI_FORMAT) -> ID3D12Resource {
    let [width, height] = size;
    crate::dlssfg::texture(
        &D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        },
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    )
    .expect("synthetic render target")
}

// Run explicitly with the Intel XeSS 3.0.2 DLLs in xess/ beside the test executable.
#[test]
#[ignore = "requires native Windows AMD hardware and the Intel XeSS runtime"]
fn xefg_hud_toggle_presents_with_and_without_pre_overlay_input() -> windows::core::Result<()> {
    let host = crate::host::host().expect("D3D12 host");
    assert!(host.is_amd(), "this probe requires a native AMD D3D12 device");
    let device = &host.device;
    let size @ [width, height] = [1280, 720];
    let format = DXGI_FORMAT_R8G8B8A8_UNORM;
    let (view, projection) = dispatch_matrices(size, [0.1, 100.0], 1.0).expect("synthetic camera");
    let transition = crate::host::transition;
    let render = D3D12_RESOURCE_STATE_RENDER_TARGET;
    let copy_source = D3D12_RESOURCE_STATE_COPY_SOURCE;
    let present = D3D12_RESOURCE_STATE_PRESENT;
    // SAFETY: all COM resources belong to the test. The queue fence completes
    // each submission before the list, descriptors, or input textures are reused.
    unsafe {
        let window = HiddenWindow(CreateWindowExW(
            WINDOW_EX_STYLE(0), windows::core::w!("STATIC"), windows::core::w!("XeSS FG HUD probe"),
            WS_POPUP, 0, 0, width as i32, height as i32, None, None, None, None,
        )?);
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let (swap, mut presenter) =
            Presentation::create_proxy(&factory, device, &queue, window.0, &desc).expect("Intel proxy swap chain");
        let mut swap = Some(swap);
        let rtv: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 3, ..Default::default()
        })?;
        let start = rtv.GetCPUDescriptorHandleForHeapStart();
        let stride = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let rtv_at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + stride * i };
        let depth = render_target(size, DXGI_FORMAT_R32_FLOAT);
        let motion = render_target(size, DXGI_FORMAT_R16G16_FLOAT);
        device.CreateRenderTargetView(&depth, None, rtv_at(1));
        device.CreateRenderTargetView(&motion, None, rtv_at(2));
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
        list.Close()?;
        let command: ID3D12CommandList = list.cast()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;

        let mut frame = 0;
        for hudless in [false, true, false] {
            let mut generated = 0;
            for iteration in 0..24 {
                frame += 1;
                let began = Instant::now();
                let token = XellFrame::new(presenter.xell.epoch(), frame as u32);
                presenter.xell.event(FrameEvent::Sleep(token.id()));
                token.mark(Kind::SimulationStart, |event| presenter.xell.event(event));
                allocator.Reset()?;
                list.Reset(&allocator, None)?;
                let proxy = swap.as_ref().unwrap();
                let back: ID3D12Resource = proxy.GetBuffer(proxy.GetCurrentBackBufferIndex())?;
                device.CreateRenderTargetView(&back, None, rtv_at(0));
                list.ResourceBarrier(&[transition(&back, present, render)]);
                list.ClearRenderTargetView(rtv_at(0), &[0.04, 0.06, 0.1, 1.0], None);
                let x = 160 + iteration * 6;
                let square = RECT { left: x, right: x + 192, top: 220, bottom: 412 };
                list.ClearRenderTargetView(rtv_at(0), &[0.9, 0.35, 0.1, 1.0], Some(&[square]));
                list.ClearRenderTargetView(rtv_at(1), &[0.5, 0.0, 0.0, 0.0], None);
                list.ClearRenderTargetView(rtv_at(2), &[-6.0, 0.0, 0.0, 0.0], None);
                list.ResourceBarrier(&[
                    transition(&depth, render, copy_source),
                    transition(&motion, render, copy_source),
                ]);
                if hudless {
                    list.ResourceBarrier(&[transition(&back, render, copy_source)]);
                }
                token.mark(Kind::SimulationEnd, |event| presenter.xell.event(event));
                token.mark(Kind::SubmitStart, |event| presenter.xell.event(event));
                assert_eq!(presenter.name_present(Some(token)), crate::host::PresentAttempt::Tagged(token));
                let gate = presenter.tag(
                    &list,
                    frame,
                    token,
                    Frame {
                        depth: &depth,
                        motion: &motion,
                        hudless: hudless.then_some((&back, size, HudlessSource::BeforeSeparatePlanes)),
                        signature: InputSignature {
                            render: size,
                            vectors: size,
                            resources: [
                                (u64::from(width), height, DXGI_FORMAT_R32_FLOAT.0),
                                (u64::from(width), height, DXGI_FORMAT_R16G16_FLOAT.0),
                            ],
                            hudless: None,
                        },
                        view,
                        projection,
                        jitter: [0.0; 2],
                        motion_scale: [1.0 / width as f32, 1.0 / height as f32],
                        reset: iteration == 0,
                    },
                );
                assert_eq!(presenter.ui_composition, hudless);
                if hudless {
                    list.ResourceBarrier(&[transition(&back, copy_source, render)]);
                }
                let hud = RECT { left: 36, right: 208, top: 32, bottom: 76 };
                list.ClearRenderTargetView(rtv_at(0), &[0.1, 0.9, 0.7, 1.0], Some(&[hud]));
                list.ResourceBarrier(&[
                    transition(&depth, copy_source, render),
                    transition(&motion, copy_source, render),
                    transition(&back, render, present),
                ]);
                list.Close()?;
                queue.ExecuteCommandLists(&[Some(command.clone())]);
                assert_eq!(gate, super::PresentGate::Presenting);
                presenter.submitted(Some(token));
                let result = presenter.present_timed(Some(token), || proxy.Present(0, DXGI_PRESENT(0)));
                generated += presenter.presented(result);
                queue.Signal(&fence, frame)?;
                assert!(
                    super::wait_for_fence(frame, began + Duration::from_secs(15), || fence.GetCompletedValue()),
                    "GPU did not finish the synthetic frame"
                );
                result.ok()?;
                std::thread::sleep(Duration::from_millis(33).saturating_sub(began.elapsed()));
            }
            println!("XeSS FG 2x with pre-overlay input={hudless}: {generated}/24 generated frames");
            assert!(generated >= 20, "expected sustained 2x generation");
        }
        assert!(presenter.shutdown(|| drop(swap.take())).is_some());
        assert!(presenter.last_diagnostic.is_none(), "{:?}", presenter.last_diagnostic);
    }
    Ok(())
}

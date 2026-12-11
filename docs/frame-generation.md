# Frame generation: what larp does itself, and the OptiScaler + MFG Unlocker setup

larp generates frames itself (F10 → **Frame generation** and **Frame generator**). This page says what works on which card, and how to add **OptiScaler** and **MFG Unlocker** yourself for 2x–6x on RTX 20/30 cards.

The OptiScaler + MFG Unlocker method for larp was worked out and tested by **maraciuca** and **ProcyonVan** (Fluxer thread *Frame Generation Method | MFG Unlocker & Optiscaler*, pack: [chelugrasu/larpcity_mfg](https://github.com/chelugrasu/larpcity_mfg)). Thank you both.

larp ships none of these third-party files, and their licences do not let us: NVIDIA's DLSS and Streamline binaries, Intel's XeSS binaries and MFG Unlocker (which carries program data derived from Intel's XeSS SDK) each come from their own source under their own terms. Get each from the place named below.

## 1. What works without adding anything

| Card | Frame generator | Multiplier |
|---|---|---|
| RTX 50 | DLSS | 2x–6x |
| RTX 40 | DLSS | 2x; 3x–6x with F10 → Frames → **MFG Unlocker** on (under *Compatibility mods*) (built in, no extra file; needs DLSS-G 310.1 or newer) |
| RTX 20/30, GTX | FSR, or MVFG | FSR 2x; MVFG up to 6x |
| AMD, Intel | FSR, or MVFG | FSR 2x; MVFG up to 6x |

DLSS frame generation does not start on RTX 20/30 cards: NVIDIA's DLSS-G needs an RTX 40 or newer. With no generator named, larp uses FSR there.

## 2. RTX 20/30: OptiScaler + MFG Unlocker (2x–6x)

How it works: larp gives DLSS frame generation's inputs (depth, motion vectors, camera) to NVIDIA Streamline. OptiScaler answers in DLSS-G's place and makes the frames with Intel's XeSS frame generation (XeFG), which runs on any DirectX 12 card. MFG Unlocker raises XeFG from 2x to multi-frame on non-Intel cards.

Needs: Windows 11 (Windows 10 is untested), an NVIDIA RTX card, a recent driver, larp started once, and DLSS as the upscaler.

The file list below is the pack's, traced back to each file's own release (the pack's DLLs are byte-identical to OptiScaler 0.9.5 and MFG Unlocker 1.7.3). The pack's users report it working on v1.2.6 and v1.3.0 with RTX 2070, 2080, 3070 and 3080 at 1080p.

### Files, and where each comes from

Close the game first. Everything goes into `Larp\bin\` (the folder of `larp.exe`).

1. **OptiScaler 0.9.5 or newer** — <https://github.com/optiscaler/OptiScaler/releases> (GPL-3.0). Copy the archive's contents into `Larp\bin\` (its DLLs, `OptiScaler.ini`, the `D3D12_Optiscaler\` and `Licenses\` folders), then rename `OptiScaler.dll` to **`dxgi.dll`**. The files this setup uses are `dxgi.dll`, `OptiScaler.ini`, and Intel's `libxess_fg.dll` and `libxell.dll`. You do not need its setup script.
2. **MFG Unlocker 1.7.3 or newer** — <https://github.com/dashdogy/MFG-Unlocker/releases>. Copy `MFGUnlocker.dll`, renamed to **`winmm.dll`**. It is unsigned; security software may ask about it.
3. **NVIDIA Streamline 2.14 or newer** — <https://github.com/NVIDIA-RTX/Streamline/releases>. Into **`Larp\bin\streamline\`**: `sl.interposer.dll`, `sl.common.dll`, `sl.dlss_g.dll`, `sl.reflex.dll`, `sl.pcl.dll` (NVIDIA's signed production DLLs; larp checks the signature). If that folder already holds them, keep them.

The pack also puts a newer `nvngx_dlss.dll` (DLSS 310.9.16, from <https://github.com/NVIDIA/DLSS>) beside `larp.exe`. larp's own DLSS model is the one in `bin\dlss\`; whether OptiScaler needs a copy beside it has not been tested here, so copy it too if DLSS does not come up.

### `OptiScaler.ini`

Change these lines and leave the rest at `auto`:

```ini
[Upscalers]
Dx12Upscaler = dlss

[FrameGen]
Enabled = true
FGInput = dlssg
FGOutput = xefg

[XeFG]
; generated frames to each: 1 = 2x, 2 = 3x, 3 = 4x, 4 = 5x
InterpolationCount = 1
```

Start at 2x. Leave `[DLSS] RenderPresetOverride` at `auto` (see *Known issues*).

### In the game

1. F10: **Upscaler** DLSS, **Frame generator** DLSS, **Frame generation** 2x, Reflex on.
2. Load a save. On the main menu and loading screens no frames are generated.
3. Insert opens OptiScaler's menu (the unlocker's panel is in it). The multiplier is OptiScaler's and the unlocker's to set: `InterpolationCount`, their menu, or with the unlocker's "follow" mode larp's F10 multiplier.

From this build on, larp finds the two tools by their version resource at start and does the rest itself:

- MFG Unlocker in `bin\` (as `winmm.dll`), `bin\mfg\` or `Larp\mfg\` is used without turning on **MFG Unlocker** in F10, and F10 then offers up to 6x.
- With OptiScaler answering for DLSS-G (`FGInput=dlssg` or `nukems`, `Enabled=true`), the Streamline backend is picked. `play.log` says `frame generation: Streamline backend picked for OptiScaler`, and names any Streamline file that is missing.
- The F10 frame generation status says whose frames they are.

On v1.3.0 and older, also turn on F10 → Frames → **MFG Unlocker** (under *Compatibility mods*) and set **Frame generation pacing** to Streamline.

To keep larp from doing this, put one of these in `Larp\user.ps1` where your build has that file (updates keep it), else in `Larp\bin\launch.ps1`:

```powershell
$env:LARP_MFG_UNLOCKER = '0'    # do not use an unlocker found in larp's folder
$env:LARP_FG_BACKEND   = 'ngx'  # keep larp's own frame generation path
```

### Removing it

Delete from `Larp\bin\`: `dxgi.dll`, `winmm.dll`, `OptiScaler.ini`, `libxess_fg.dll`, `libxell.dll`, `libxess.dll`, `RTXMFG-*`, `RTX40MFG-*`, and `D3D12_Optiscaler\` if you added it. The game then runs as before.

## 3. Known issues

- **Flicker of things that stand still on screen while the camera moves (a driven car's bumper and wheels), v1.2.5–v1.2.6.** The Streamline backend gave the generator no camera in those versions (#3838). Fixed in v1.3.0: update.
- **Surfaces shimmer or flicker after installing a pack.** Some packs' `OptiScaler.ini` force a DLSS preset (`[DLSS] RenderPresetOverride = true`, `RenderPresetForAll = 1`). Set `RenderPresetOverride = auto`. larp warns about this line in `play.log`.
- **Black, wrong or late textures, stutter.** XeFG, OptiScaler and DLSS all take video memory that larp's streaming budget does not know about. On an 8 GB card lower the stream budget by about 1 GB, use 2x or 3x, and DLSS Balanced or Performance. 16 GB of system memory is tight as well.
- **"DLSS frame generation could not start on this GPU" (#4478).** That is MFG Unlocker's own message: its DLSS-G start failed on an RTX 20/30 card and it holds frame generation off. Without OptiScaler it has no other route. Add OptiScaler as above, or set the frame generator to FSR. larp now says this at start and in F10 when frame generation is on and nothing is generated.
- **Nothing above 2x in F10.** On v1.3.0 and older this is **MFG Unlocker** (F10 → Frames) being off (importing a settings file without it, or resetting the menu): the unlocker's `winmm.dll` is loaded all the same, but larp holds DLSS at what the card gives. From this build on the unlocker is known by its file. If one of the tools' own files was edited, put the original back.
- **An FPS counter disappears when it is moved out of the top left corner.** Reported once and not traced yet (it is not established whether it was OptiScaler's counter, the unlocker's or larp's F9 panel). Leave the position at its default.
- **`nv-profile --mb`** sets the NVIDIA driver's shader heap for larp. It has nothing to do with frame generation and is not needed for this.
- **Generated frames are not free.** They do not lower input delay; 5x on a card that renders 20 frames a second still answers like 20.

## 4. AMD and Intel

FSR frame generation (2x) and MVFG (up to 6x) are built in and need nothing added. FSR's multi-frame mode is not in the FidelityFX runtime larp loads. The OptiScaler route above starts from DLSS frame generation's inputs, which larp offers on NVIDIA cards only; it is untested on AMD and Intel.

## 5. Direct XeSS Frame Generation (opt-in, 2x)

larp can present through Intel's own XeSS Frame Generation swap chain instead of the generator above. It is a separate, explicit choice — **XeSS Frame Generation** in F10 → Picture → **Frame generator** (or `LARP_FRAME_GENERATOR=xefg`) — and frame generation stays off by default. It uses the upscaler already selected (FSR on AMD, DLSS on NVIDIA) for its depth and motion-vector inputs; it does not change which upscaler runs, and it never falls back to another generator for the run.

**Target:** AMD Radeon and NVIDIA GeForce, on native Windows and through Wine/Proton, at 2x. **Verified in this build:** nothing — no card, Windows installation or Proton prefix was exercised for this change yet. Treat this section as installation and behaviour guidance, not as a confirmed-working report.

### What to install

1. Download the official [Intel XeSS SDK 3.0.2 release](https://github.com/intel/xess/releases/tag/v3.0.2).
2. From the archive, copy the 64-bit **`libxell.dll`** and **`libxess_fg.dll`** into a folder named `xess` next to `larp.exe` (usually `bin\xess\`). larp downloads nothing.
3. Keep the Microsoft Visual C++ runtime the SDK needs in the prefix or `System32` (the standard redistributable). A missing dependency makes XeSS unavailable; larp says so instead of guessing.

The pinned files are, from the official zip:

| File | Size (bytes) | SHA-256 |
|---|---|---|
| `libxell.dll` | `415368` | `d2030dcd694fda8f2ec7e044b13e6db8f0b56d4ba9113a5efad334e3f3ded8c7` |
| `libxess_fg.dll` | `22957432` | `ec5e0c65e075570c6ede72618bb666d0be0c2e10b2ea9762c0fe8cb8e375ab27` |

The SDK zip itself is SHA-256 `88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990`. larp checks both files' exact size and SHA-256 before either module is loaded, holds both open until both have loaded, and loads `libxell.dll` first. A missing, truncated or modified file, or a copy of either DLL that something else already loaded into the process, makes XeSS unavailable for that run: larp presents natively, says why, and never substitutes another generator. Restart after correcting the files.

If F10 reports a `.local` DLL redirection file or folder, remove the named item and restart.

### In the game

1. Pick an upscaler (FSR on AMD, DLSS on NVIDIA) and its quality mode.
2. F10 → Picture → **Frame generator** → **XeSS Frame Generation**, then set **Frame generation** to **2x**, then **Restart**. Switching to or from XeSS Frame Generation changes the swap chain, so it always takes a restart.
3. In game, turning frame generation off and back on (or changing 2x to 3x–6x) is live: XeSS still makes one generated frame to each, so any requested multiplier of 2x or more runs at an effective 2x and F10 shows the cap. Off is pass-through; the requested count is not rewritten.
4. F9 shows the generated/presented counts and the F10 status line says whether XeSS is active, starting, waiting for inputs, or unavailable.

### Limits and conflicts

- **Upscaler inputs are required.** Depth, motion vectors, camera jitter and frame constants come from the selected upscaler's dispatch. The title's menu and loading screens present the rendered frame only; generation recovers once a game frame supplies valid inputs.
- **External frame-generation tools conflict.** A detected external injector (including an installed but inactive OptiScaler, and MFG Unlocker) prevents the proxy from being created: remove or disable it and restart. larp does not unload or reconfigure third-party code, and does not combine two presentation owners.
- **HUD-less colour is optional.** larp tags the frame before the title's interface when a size/format-matched capture is available; otherwise it interpolates the composited frame with automatic UI composition.
- **Supported outputs:** SDR `R8G8B8A8_UNORM`/`B8G8R8A8_UNORM` and HDR10 `R10G10B10A2_UNORM` (with the existing PQ colour space) start the proxy. FP16/scRGB or another output format presents natively with a stated reason; if an active proxy's output stops being one it presents, that frame is not presented through it: XeSS is retired and native presentation resumes at that output until a restart.
- **If the SDK refuses to stop interpolating** (for example a live Off it rejects), that Present is skipped, the proxy is retired, and real frames continue natively; F10 shows the stated reason and XeSS needs a restart.
- **2x cap.** The target matrix gets one generated frame per title frame. `5x`/`6x` requests run at 2x and say so.
- **Returning to the previous generator:** select **DLSS**/**FSR**/etc. (or unset `LARP_FRAME_GENERATOR`) and restart. Frame generation is off by default and the automatic DLSS → FSR choice is unchanged.

<p align="center">
  <a href="https://aokie.com/">
    <img src="site/assets/aokie.png" width="100%" alt="Aokie connects your mobile to OAIY over Bluetooth. A caller’s haircut request arrives in a FormLogic SoftN app. Open the Aokie demo." />
  </a>
</p>

<p align="center">
  <a href="https://aokie.com/"><strong>Hear the 26-second demo</strong></a> ·
  <a href="https://aokie.com/#how">How it works</a> ·
  <a href="https://aokie.com/#apps">Try the SoftN apps</a> ·
  <a href="https://aokie.com/#faq">FAQ</a>
</p>

# Aokie Phone Bridge

When your business mobile rings, **Aokie** carries the call over Bluetooth to
**OAIY Desktop**. OAIY’s Front desk agent answers in your chosen voice, using your
greeting, hours and services. **FormLogic** turns the call into records your team
can act on in a **SoftN app**. You keep your phone, number and carrier.

**Hardware beta** · [Check compatibility](#supported-hardware) · [Install in OAIY](#install-it-into-oaiy) · [Build from source](#build-from-source) · [Documentation](#documentation)

> [!NOTE]
> Aokie is **proprietary, source-available software**. It isn’t open source.
> The integration is included with [paid FormLogic plans](https://formlogic.com/#pricing).

## From a call to a booking request

> **Sam** “Hi, could I book a haircut for Friday morning?”
>
> **Receptionist** “I can send a request for Friday at ten. Does that work for you?”
>
> **Sam** “Yes, that’s great!”

Aokie sends `aokie.appointment.requested` through OAIY to the connected FormLogic
app. The salon sees **Sam Taylor · Haircut · Friday at 10 am**. Staff can check the
transcript, look at the calendar and call Sam back. The request stays pending until
a person or a configured booking workflow confirms it.

[Try the interactive examples](https://aokie.com/#apps) to review Sam’s request,
confirm a dog walk or send a takeaway order to the kitchen. The demo includes
audio and captions. It uses fictional calls and never connects to your phone.

<p align="center">
  <img src="docs/readme-assets/front-desk-demo-desktop.png" width="100%" alt="The FormLogic front desk showing completed calls, a missed call and follow-up work" />
  <br /><sub>The editable Aokie Receptionist app in FormLogic with fictional records · <a href="docs/readme-assets/front-desk-demo-mobile.png">Mobile view</a> · <a href="docs/readme-assets/appointments-demo-desktop.png">Appointments</a></sub>
</p>

## Supported hardware

Start with **Windows 10 or 11 x64**, a **dedicated USB Bluetooth adapter** and an
**Android phone or iPhone** with hands-free calling (HFP). The Pixel 9a is the
most tested handset. SMS needs message access (MAP) and contacts need phone book
access (PBAP).

| USB adapter | Hardware IDs | Test coverage |
| --- | --- | --- |
| Broadcom BCM20702 | `0a5c:21e8` or `0a5c:21ec` | Certified for calls, two-way audio and SMS |
| Realtek RTL8761 | `0bda:8771` | Beta · Aokie loads firmware at startup |
| CSR CSR8510 A10 | `0a12:0001` | Beta · audio varies by firmware |

Read the [hardware guide](docs/HARDWARE.md) before changing drivers. Built-in
Bluetooth alone can’t carry Aokie’s call audio. On Windows, the WinUSB driver
reserves the adapter for Aokie. **Restore driver** returns it to Windows.

[Apple silicon](docs/HARDWARE.md#macos) and [Linux x86_64](docs/HARDWARE.md#linux)
bundles are in beta. Mac testing has covered calls. Linux testing has used a
simulated adapter. Check the guide for current platform limits.

## Install it into OAIY

1. **Install the plugin.** Get [OAIY Desktop](https://oaiy.com/desktop.html) and the
   [Aokie release ZIP](https://github.com/f2i-com/aokie.com/releases) for your
   platform. In OAIY, choose **Plugins → Install a plugin** and select the ZIP.
   Review the requested permissions. Only install bundles you trust.
2. **Set up voice and Bluetooth.** Choose what Aokie can access in **Consent**.
   The wizard checks OAIY Voice and a loaded language model in **Engines**.
   Select the dedicated adapter, follow the driver prompts, then pair your
   mobile with **Aokie AI Assistant**. Confirm the same code on both screens.
3. **Introduce your business.** Enter your greeting, hours and services. Select
   **Answer calls and texts with OAIY**. Keep OAIY running and your phone within
   Bluetooth range. Auto-answer and outbound calls are opt-in.
4. **Connect FormLogic.** Link your account and connect OAIY to the **Aokie
   Receptionist** starter. To use your own hosted SoftN app, open **Overview →
   Aokie receptionist → Set up Aokie** as its owner. Choose the receptionist,
   check who can see the records and share the forms you need.
5. **Make a test call.** Limit answering to a number you control. Call from that
   number and request a fictional appointment. Choose **Open front desk** and check
   the caller, service and requested time before enabling wider access.

Sharing **Calls** and **Appointments** adds a **Front desk** view to your
existing app. Its home screen stays in place. To customise the starter itself,
choose **Download editable app** in FormLogic.

[Follow the setup guide](https://formlogic.com/aokie) · [Connect an existing SoftN app](https://github.com/f2i-com/formlogic.com/blob/main/docs/CONNECTED_APPS.md#bring-aokie-into-an-existing-app) · [Troubleshoot calls or audio](https://github.com/f2i-com/formlogic.com/blob/main/docs/AOKIE_TROUBLESHOOTING.md)

### Choose how callers are heard and answered

With Aokie 0.0.10 and OAIY Desktop 0.1.36 or later, open **Services → OAIY Voice**.
Finish any active call and stop the service before switching. **Install** the
selected engine, then choose **Start**.

| Engine | Best for |
|---|---|
| Lightweight WebGPU | English calls with Serena. Recognition and synthesis use the GPU when available and fall back to CPU independently. |
| Lightweight CPU | The same English recognition and Serena voice, with all GPU memory available to other workloads. |
| Standard | Using your own saved voice clip. |

Check **AI Receptionist → Overview** to see your selected engine. While local
WebGPU speech runs, **Hearing** and **Speaking** show the device each uses.
**CPU fallback** means the call can continue. A selected paired computer
handles speech remotely. Older hosts may only report the voice name.

Both lightweight engines share about 17 MB of speech files, installed once
by OAIY. WebGPU adds about 20–40 MB for its runtime. Aokie sends the same
call audio to OAIY in all three modes. It needs no separate voice downloads,
and the Front desk agent still needs a language model.
[Voice setup and troubleshooting](https://github.com/f2i-com/oaiy.com/blob/main/platform/desktop/docs/lightweight-voice.md)

<details>
<summary><strong>See pairing and live call controls in OAIY</strong></summary>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/readme-assets/receptionist-setup-pairing-dark.png" />
    <img src="docs/readme-assets/receptionist-setup-pairing-light.png" width="720" alt="The pairing step asks you to match the code on your phone" />
  </picture>
</p>
<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/readme-assets/receptionist-overview-dark.png" />
    <img src="docs/readme-assets/receptionist-overview-light.png" width="100%" alt="The receptionist overview with one live call, another waiting and all events delivered" />
  </picture>
  <br /><sub>Plugin screens captured with a simulated host and fictional callers.</sub>
</p>

</details>

## Call controls and privacy

- **Choose who gets through.** Screen numbers, answer manually or let the agent
  pick up. Callers can interrupt. [Aokie Companion](apps/aokie-mobile/README.md)
  lets a person listen, take over and hand a live call back. Call waiting and
  hold depend on the phone and carrier.
- **Choose what to share.** Bluetooth, contacts, texts, transcription, recording
  and remote captions have separate permissions. OAIY can run voice and language
  models locally. Any remote provider you enable receives the audio or text it
  needs. Aokie downloads no models.
- **Check delivery.** Aokie queues call and text events in a local SQLite outbox
  and retries delivery to the host. Windows DPAPI protects stored transcript and
  SMS content. For outbound SMS, *sent* means the phone accepted the message.
  Carrier delivery can still fail. See the [Android 17 messaging issue](docs/HARDWARE.md#android-17-texts-held-by-the-google-messages-beta).

## Build from source

On Windows x64, install **Rust 1.90+** with the MSVC toolchain, **Visual Studio
2022 C++ Build Tools**, **LLVM** and **Node.js 22**. The [Cargo configuration](.cargo/config.toml)
looks for libclang in `C:\Program Files\LLVM\bin`. For macOS and Linux, see the
[platform notes](docs/HARDWARE.md) and [Unix bundle script](scripts/bundle-unix.sh).

Name the plugin explicitly because the default workspace build skips it. The
`voice` feature adds audio streaming to OAIY and echo cancellation.

```powershell
cargo build --locked -p aokie-plugin --features voice
```

### Test

```powershell
node scripts/check-receptionist-ui.mjs
node scripts/check-receptionist-setup.mjs
cargo test --locked --workspace
cargo test --locked -p aokie-plugin --features voice -- --test-threads=2
cargo clippy --locked --workspace --all-targets
```

The two screen checks use a simulated host and need no phone. For transport tests,
use the [virtual dongle](scripts/virtual-dongle/README.md). The full
[release checks](scripts/check-release.ps1) compare contracts with a sibling
`formlogic.com` checkout or the directory set in `FORMLOGIC_REPO`.

### Release build

<details>
<summary><strong>Windows driver helper, signing and managed beta</strong></summary>

Production builds need the [Microsoft-signed WinUSB package](drivers/winusb/README.md).
Set `AOKIE_EXPECTED_DRIVER_INF_SHA256` and `AOKIE_EXPECTED_DRIVER_CAT_SHA256` to
the hashes of that exact INF and catalog. Build the helper first.

```powershell
$env:AOKIE_EXPECTED_HELPER_SHA256 = 'helper-build-placeholder'
cargo build --locked -p aokie-dongle --bin aokie-driver-helper --release
```

Sign the helper before computing its final hash. Pin the hash in the plugin.

```powershell
$env:AOKIE_EXPECTED_HELPER_SHA256 = (Get-FileHash target/release/aokie-driver-helper.exe -Algorithm SHA256).Hash.ToLower()
cargo build --locked -p aokie-plugin --features voice --release
```

For a **managed beta**, use the separate build below. The helper creates a local
driver signing certificate and installs it in the machine-wide Windows trust
stores with operator approval. Review the [driver guidance](docs/HARDWARE.md)
and [security policy](SECURITY.md) before installation.

```powershell
$env:AOKIE_EXPECTED_HELPER_SHA256 = 'helper-build-placeholder'
cargo build --locked -p aokie-dongle --bin aokie-driver-helper --features managed-beta-driver --release
$env:AOKIE_EXPECTED_HELPER_SHA256 = (Get-FileHash target/release/aokie-driver-helper.exe -Algorithm SHA256).Hash.ToLower()
cargo build --locked -p aokie-plugin --features voice,managed-beta-driver --release
```

Run the [release workflow](.github/workflows/ci.yml) manually in GitHub Actions
to package bundles. Managed beta builds use a separate prerelease tag. Their
Windows executables lack Authenticode signatures. OAIY checks the signed package
manifest, so changing any installed file invalidates the bundle. Use the
[bundle asset check](scripts/verify-bundle-assets.ps1) before distribution.

</details>

## Documentation

| Start here | What you’ll find |
| --- | --- |
| [Development guide](docs/DEVELOPMENT.md) | Repository map, build options, Companion tests and release packaging |
| [Architecture](docs/ARCHITECTURE.md) · [Plugin source](crates/aokie-plugin/) | Bluetooth audio, the call loop, the receptionist screen and event delivery |
| [Plugin contract](docs/FORMLOGIC_PLUGIN_CONTRACT.md) · [Schemas](docs/contracts/) | JSON-RPC over stdio, the setup wizard, commands and events for OAIY Desktop and FormLogic Desktop |
| [FormLogic operations](https://github.com/f2i-com/formlogic.com/blob/main/docs/AOKIE_OPERATIONS.md) | Routing, diagnostics, retention and event recovery |
| [Companion](apps/aokie-mobile/README.md) · [Self-hosting](deploy/companion-self-host/README.md) | Taking over a call, device access and the signalling gateway |
| [Landing page](docs/LANDING_PAGE.md) · [Site source](site/) | Local preview, animation, audio, captions and browser tests |
| [All guides](docs/README.md) · [Security](SECURITY.md) | Protocol fixtures, dependencies, release signing and private reporting |

## Licence

Aokie is proprietary and source-available (`LicenseRef-Proprietary`). Contact
[FormLogic](mailto:hello@formlogic.com) for licensing terms. [Vendored code](vendor/README.md)
retains its own licences.

Report suspected vulnerabilities privately to [the@lance.name](mailto:the@lance.name?subject=SECURITY)
with `SECURITY` in the subject.

# Working on Aokie

See [Build from source](../README.md#build-from-source) for prerequisites, the Windows driver helper and release builds. Run these commands from the repository root.

## Pick a build

| Command | Behaviour |
| --- | --- |
| `cargo build --locked -p aokie-plugin` | Texts, contacts and call control. The phone rings through. |
| `cargo build --locked -p aokie-plugin --features voice` | Call audio through OAIY with echo cancellation. |
| `cargo build --locked -p aokie-plugin --features voice,managed-beta-driver` | Call audio and the separate managed pilot driver flow. |

The plugin is outside the default Cargo workspace members. Debug builds don’t require release hash pins. Aokie uses OAIY’s voice gateway and ships no speech models.

## Check a change

Run the [basic tests](../README.md#test) first. The [release check](../scripts/check-release.ps1) covers feature combinations, tests, Clippy, cross-repository contracts and the self-host render test. It looks for a sibling FormLogic checkout or the directory in `FORMLOGIC_REPO`. Optional checks include `-Companion`, `-Audit`, `-Fmt`, `-Msrv` and `-AndroidTarget`.

To check Companion and both Rust dependency locks separately, run the following commands.

```powershell
cargo test --locked -p aokie-protocol -p aokie-mobile
Push-Location apps/aokie-mobile
try {
    npm ci
    npm test
    npm run build
} finally {
    Pop-Location
}
cargo audit
cargo audit -f deploy/companion-self-host/container-workspace/Cargo.lock
```

For the Linux and macOS libusb path, [virtual-dongle](../scripts/virtual-dongle/README.md) runs the transport against a simulated controller in a Linux container. Use `WITH_PLUGIN=1` to include the full plugin. A simulated adapter cannot establish which phones, radios or carriers support call waiting, hold or callbacks.

## Packaging and signing

Run the [release workflow](../.github/workflows/ci.yml) manually. Its build jobs use locked dependencies. Separate signing steps receive the certificates and package key. Check the resulting signature against OAIY’s pinned key and review the dependency advisories before distributing a build.

- The Windows production bundle contains the plugin, driver helper, manifest, definitions, UI, the Microsoft-signed WinUSB driver package and Realtek firmware. Sign the helper before pinning its final hash in the plugin. Check the package with `scripts/verify-bundle-assets.ps1 -Bundle <directory> -DriverPackage`.
- The managed beta uses `bundle: managed-beta` with a tag containing `managed-beta`. It publishes a prerelease. The Windows executables lack Authenticode signatures. The bundle omits the driver package and uses a signed package manifest. Run the same bundle check without `-DriverPackage`.
- The managed driver installer asks for approval per install. The helper creates a local certificate, signs the device catalog and deletes the private key. Windows trusts the certificate in the machine-wide Root and TrustedPublisher stores. See the [hardware guide](HARDWARE.md) and [security policy](../SECURITY.md) before using this path. Use **Restore driver** to release a dedicated dongle back to Windows.
- The Mac and Linux jobs use [bundle-unix.sh](../scripts/bundle-unix.sh) with `AOKIE_BUNDLE_STRICT=1` after the Unix tests. They bundle libusb and its licence and source, and omit the Windows driver helper. Check the [macOS notes](HARDWARE.md#macos) for Apple signing, notarisation and minimum OS details. The workflow can attach a Mac build to an existing tag through `attach_macos_to`.

Each release includes checksums and manifests. The package signer signs `package-manifest.json`, which OAIY checks on install. Modifying a listed asset invalidates that signature.

## Repository map

| Path | Responsibility |
| --- | --- |
| [aokie-plugin](../crates/aokie-plugin/) | Plugin host protocol, call loop, event outbox, manifest and receptionist screen |
| [aokie-bluetooth](../crates/aokie-bluetooth/) | USB transport, Bluetooth protocols, hands-free audio, mSBC, texts and phone book access |
| [aokie-dongle](../crates/aokie-dongle/) | Adapter discovery, WinUSB setup and recovery, driver helper and radio events |
| [aokie-winbt](../crates/aokie-winbt/) | Optional native Windows Bluetooth backend |
| [aokie-core](../crates/aokie-core/) | Policy, adapter catalogue, contracts and security |
| [aokie-protocol](../crates/aokie-protocol/) | Companion messages, snapshots and shared test fixtures |
| [aokie-realtime](../crates/aokie-realtime/) · [aokie-media](../crates/aokie-media/) | Companion signalling and the native WebRTC bridge |
| [package-signer](../crates/package-signer/) | Signing and verification of plugin bundles |
| [Companion](../apps/aokie-mobile/) · [self-hosting](../deploy/companion-self-host/) | Tauri client, gateway, Traefik and TURN relay |
| [Drivers](../drivers/winusb/) · [scripts](../scripts/) | Windows driver package, checks and packaging tools |
| [Site](../site/) · [docs](./) | Public demo, guides, fixtures and screenshots |
| [GLib](../vendor/glib/) | Patched vendored dependency |

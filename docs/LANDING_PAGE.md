# Aokie landing page

The [site](../site/index.html) is a static site with no build step. Serve the contents of `site/` as a directory. All fonts, images, scripts and audio use relative paths. The only links out are to FormLogic, OAIY and the Aokie repository. The walkthrough is a simulation. It never connects a phone, requests microphone access or writes business data.

## Local preview

From the repository root, run `python -m http.server 4178 --bind 127.0.0.1 --directory site` and open [the local preview](http://127.0.0.1:4178/). A static host should serve MP3 as `audio/mpeg`, WebP as `image/webp` and WOFF2 as `font/woff2`. Enable byte ranges so the browser can seek without downloading the recording a second time.

Include the hidden `.htaccess` file on Apache hosts. It disables directory listings, registers WebP and asks browsers to revalidate HTML, CSS and JavaScript.

- **Play demo** opens a 26-second walkthrough. The narration begins on a user gesture. The audio clock drives the six scenes and their speaker-labelled captions. When audio fails or makes no progress for three seconds, the demo continues from that point with captions.
- **How it works** opens full screenshots of the plugin and hosted app. The four PNGs come from [the README captures](readme-assets/README.md) and contain fictional data.
- **SoftN apps** lets visitors review a salon request, confirm a walk or create a kitchen ticket. The reset button only resets the selected business. Nothing is saved on reload.
- **FAQ** explains hardware, permissions, paid FormLogic integration and Aokie’s proprietary, source-available status. The lightweight voice link opens the WebGPU and CPU setup advice.

## Assets

The illustrated telephone is an original Blender render. The static cover is `assets/hello.webp`. The 4-second animated loop in `assets/ring.webp` loads when the artwork enters the viewport, unless the visitor has reduced motion or a supported data-saving preference enabled. A pause control returns to the static render.

The local `tts.computer/voice-synth` engine produced the narration, caller and receptionist tracks. The combined recording is `audio/aokie.mp3`. To change it, update the `cues` in `app.js` and the timeline length in `index.html`. The hosted copy needs no speech engine. DM Sans and Plus Jakarta Sans are the Aokie Companion font files. Their [OFL licence](../site/assets/OFL.txt) travels with the page.

## Browser checks

The smoke test uses Playwright only during development. With Playwright available to Node, run `node scripts/check-site.mjs http://127.0.0.1:4178/`. To install the test tooling outside the repository and check all three browser engines in PowerShell, keep the preview running and run the following commands in a second terminal.

```powershell
$tools = Join-Path $env:TEMP 'aokie-site-test'
npm install --prefix $tools playwright@1.63.0
$env:NODE_PATH = Join-Path $tools 'node_modules'
& (Join-Path $tools 'node_modules/.bin/playwright.cmd') install chromium firefox webkit
foreach ($browser in 'chromium','firefox','webkit') {
    $env:SITE_BROWSER = $browser
    node scripts/check-site.mjs http://127.0.0.1:4178/
    if ($LASTEXITCODE -ne 0) { throw "Page checks failed in $browser" }
}
```

The checks cover screen widths from 320 to 1440 pixels, the mobile menu, reduced motion, screenshots, business actions, reset, playback, muting, captions, seeking and the transition to the SoftN simulation. Chromium also tests captions when the audio file is unavailable or playback stalls. On a runner without an audio output, set `SITE_NO_AUDIO=1` for the affected browser to allow caption-only playback. Check full narration separately on a working audio device.

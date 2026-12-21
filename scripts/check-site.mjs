// See docs/LANDING_PAGE.md for Playwright setup and local preview instructions.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const pw = createRequire(import.meta.url)('playwright');
const engine = process.env.SITE_BROWSER ?? 'chromium';
const browser = await pw[engine].launch();
const url = process.argv[2] || new URL('../site/index.html', import.meta.url).href;
const page = await browser.newPage({ reducedMotion: 'reduce' });
page.setDefaultTimeout(6200);
const errors = [];
page.on('pageerror', (e) => errors.push(e.message));
const el = (s) => page.locator(s);

try {
  await page.goto(url);
  await page.evaluate(() => document.fonts.ready);
  await el('#voice summary').click();
  await el('a[href="#voice"]').click();
  assert.ok(await el('#voice').evaluate(d => d.open && d.textContent.includes('Lightweight WebGPU')));
  for (const width of [320, 360, 390, 600, 768, 850, 851, 1024, 1200, 1440]) {
    await page.setViewportSize({ width, height: 844 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width);
    assert.ok(await el('.motion-btn').isHidden());
    assert.ok(await el('.receiver').evaluate((img) => img.naturalWidth > 0));
    if (width <= 850) {
      await el('.nav-btn').click();
      assert.ok(await el('nav').isVisible());
      await page.keyboard.press('Escape');
      assert.ok(await el('nav').isHidden());
    }
  }
  for (const width of [375, 1280]) {
    await page.setViewportSize({ width, height: 800 });
    for (const [i, next] of ['Reviewed', 'Confirmed', 'Sent'].entries()) {
      await el('[data-app="' + i + '"]').click();
      assert.equal(await el('#state').textContent(), 'To review');
      await el('#action').click();
      assert.equal(await el('#state').textContent(), next);
      await el('#reset').click();
      assert.equal(await el('#state').textContent(), 'To review');
      await el('[data-shot="' + i + '"]').click();
      await el('#screenshot').evaluate((img) => img.decode());
      await page.keyboard.press('ArrowRight');
      assert.equal(await el('#counter').textContent(), i + 2 + ' / 4');
      await el('#screenshot').evaluate((img) => img.decode());
      await el('#close-shot').click();
    }
    await el('.hero [data-demo]').click();
    await page.waitForFunction(() => document.querySelector('#seek').valueAsNumber > 0.15);
    const fallback = await el('#audio-status').textContent();
    if (!process.env.SITE_NO_AUDIO) assert.equal(fallback, '');
    if (!fallback) {
      assert.ok(await el('audio').evaluate((audio) => !audio.paused && audio.currentTime > 0));
      await el('#sound').click();
      assert.equal(await el('audio').evaluate((audio) => audio.muted), true);
      await el('#sound').click();
      await el('#cc').click();
      assert.ok(await el('#caption').isHidden());
      await el('#cc').click();
    }
    await el('#toggle').click();
    assert.equal(await el('#toggle').getAttribute('aria-label'), 'Play');
    const speakers = ['Narrator', 'Narrator', 'Caller', 'Receptionist', 'Narrator', 'Narrator'];
    for (const [i, time] of [2, 6, 10, 14, 17, 22].entries()) {
      await el('#seek').evaluate((s, t) => {
        s.value = t;
        s.dispatchEvent(new Event('input'));
      }, time);
      assert.ok(await el('.scene').nth(i).isVisible());
      assert.equal(await el('#caption b').textContent(), speakers[i]);
      assert.ok(await el('#demo').evaluate((d) => d.scrollWidth <= d.clientWidth));
    }
    await el('#toggle').click();
    await page.waitForFunction(() => document.querySelector('#seek').valueAsNumber > 22.05);
    await el('#open-record').click();
    assert.ok(!(await el('#demo').isVisible()));
    assert.equal(await el('#subject').textContent(), 'Haircut');
    assert.equal(await el('audio').evaluate((audio) => audio.paused), true);
    console.log(engine, width, fallback || 'audio, seeking and captions OK');
  }
  if (engine === 'chromium') {
    // The last action takes us to the desk. Motion loads on entering the hero.
    await el('.receiver').scrollIntoViewIfNeeded();
    await page.emulateMedia({ reducedMotion: 'no-preference' });
    await el('.motion-btn').click();
    assert.ok((await el('.receiver').getAttribute('src')).endsWith('/hello.webp'));
    await el('.motion-btn').click();
    assert.ok((await el('.receiver').getAttribute('src')).endsWith('/ring.webp'));
  }
  if (engine === 'chromium' && /^https?:/.test(url)) {
    // A hung audio device should also switch to the subtitle clock.
    await page.reload();
    await page.evaluate(() => { document.querySelector('audio').play = () => new Promise(() => {}); });
    await el('.hero [data-demo]').click();
    await page.waitForFunction(() => document.querySelector('#seek').valueAsNumber > 0.1);
    assert.match(await el('#audio-status').textContent(), /subtitles/);
    await page.keyboard.press('Escape');
    await page.route('**/audio/aokie.mp3', (route) => route.abort());
    await page.reload();
    await el('.hero [data-demo]').click();
    await page.waitForFunction(() => document.querySelector('#seek').valueAsNumber > 0.1);
    assert.match(await el('#audio-status').textContent(), /subtitles/);
    assert.ok(await el('#caption').isVisible());
    await page.keyboard.press('Escape');
  }
  assert.deepEqual(errors, []);
} finally {
  await browser.close();
}

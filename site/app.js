'use strict';

const one = (selector) => document.querySelector(selector);
const all = (selector) => Array.from(document.querySelectorAll(selector));

const peaks = [6, 15, 10, 23, 17, 31, 13, 21, 8, 19, 29, 16, 12, 26, 19, 10, 22, 14, 6];
for (const bar of all('.bars')) {
  peaks.forEach((height, i) => {
    const peak = document.createElement('i');
    peak.style.setProperty('--h', height);
    peak.style.setProperty('--i', i);
    bar.append(peak);
  });
}

function icon(button, name, label) {
  button.querySelector('use').setAttribute('href', '#' + name);
  button.setAttribute('aria-label', label);
}

const nav = one('#nav');
const menu = one('.nav-btn');
one('a[href="#voice"]').addEventListener('click', () => { one('#voice').open = true; });
function showMenu(open) {
  nav.classList.toggle('open', open);
  menu.setAttribute('aria-expanded', String(open));
  icon(menu, open ? 'x' : 'menu', open ? 'Close menu' : 'Menu');
}
menu.onclick = () => showMenu(!nav.classList.contains('open'));
document.addEventListener('click', (e) => {
  if (!menu.contains(e.target)) showMenu(false);
});
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && nav.classList.contains('open')) {
    showMenu(false);
    menu.focus();
  }
});

// Keep the initial render small. Skip the animated render on reduced motion or data.
const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
const phone = one('.receiver');
const image = new Image();
const idlePhone = phone.src;
let visible = false;
let frozen = false;
const motionButton = one('.motion-btn');
motionButton.onclick = () => {
  frozen = !frozen;
  icon(motionButton, frozen ? 'play' : 'pause', frozen ? 'Play animation' : 'Pause animation');
  document.body.classList.toggle('frozen', frozen);
  motion();
};
function motion() {
  const enabled = !reducedMotion.matches && !navigator.connection?.saveData;
  const animate = enabled && visible && !frozen;
  motionButton.hidden = !enabled || !image.naturalWidth;
  if (animate && !image.src) image.src = 'assets/ring.webp';
  phone.src = animate && image.naturalWidth ? image.src : idlePhone;
}
image.onload = motion;
reducedMotion.addEventListener('change', motion);
new IntersectionObserver(([entry]) => {
  visible = entry.isIntersecting;
  motion();
}).observe(phone);

// Screenshots from docs/readme-assets, captured with fictional data.
const screenshots = [
  [
    'Pair your phone',
    'receptionist-setup-pairing-light',
    'Compare the codes on both devices. Confirm only when they match.',
  ],
  [
    'Aokie in OAIY Desktop',
    'receptionist-overview-light',
    'Check the paired phone, live calls and event delivery in the receptionist overview.',
  ],
  [
    'FormLogic front desk',
    'front-desk-demo-desktop',
    'The editable SoftN starter brings calls, appointments, transcripts and follow-ups together.',
  ],
  [
    'Front desk on mobile',
    'front-desk-demo-mobile',
    'Open the same SoftN app on a smaller screen to catch up on calls.',
  ],
];
const gallery = one('#gallery');
let picture = 0;
function showPicture(n) {
  picture = (n + screenshots.length) % screenshots.length;
  const [title, file, description] = screenshots[picture];
  one('#shot-title').textContent = title;
  one('#shot-detail').textContent = description;
  one('#large-shot').href = one('#screenshot').src = 'assets/' + file + '.png';
  one('#screenshot').alt = title + ' with example data';
  one('#counter').textContent = picture + 1 + ' / ' + screenshots.length;
}
for (const button of all('[data-shot]')) {
  button.onclick = () => {
    showPicture(Number(button.dataset.shot));
    gallery.showModal();
  };
}
one('#close-shot').onclick = () => gallery.close();
one('#prev-shot').onclick = () => showPicture(picture - 1);
one('#next-shot').onclick = () => showPicture(picture + 1);
gallery.onkeydown = (event) => {
  if (event.key === 'ArrowRight') showPicture(picture + 1);
  if (event.key === 'ArrowLeft') showPicture(picture - 1);
};

// Fictional examples. No account, Bluetooth permission or live API is needed.
const examples = [
  {
    name: 'Clover Salon',
    queue: 'Appointment requests',
    subject: 'Haircut',
    fields: { Customer: 'Sam Taylor', When: 'Friday, 10:00 AM', Service: 'Haircut' },
    chat: [
      'Hi, could I book a haircut for Friday morning?',
      'I can send a request for Friday at ten. Does that work for you?',
      'Yes, that’s great!',
    ],
    event: 'aokie.appointment.requested',
    prompt: 'Check the request against the call before following up with Sam.',
    action: 'Mark as reviewed',
    state: 'Reviewed',
    result: 'Ready for follow-up. Check the salon calendar and contact Sam to confirm a time.',
  },
  {
    name: 'Happy Tails',
    queue: 'Walk requests',
    subject: 'Morning walk',
    fields: { Customer: 'Casey Lee', When: 'Monday, 8:00–8:30 AM', Dog: 'Pepper · Carlton' },
    chat: [
      'Can you walk Pepper on Monday morning in Carlton?',
      'Would a half-hour walk at eight work?',
      'Perfect. Please put us down for that.',
    ],
    event: 'aokie.appointment.requested',
    prompt: 'You’ve checked Casey’s details. A walker is free, with time for travel.',
    action: 'Confirm walk',
    state: 'Confirmed',
    result: 'Pepper’s walk is on the schedule. The request is now marked as confirmed.',
  },
  {
    name: 'Basil & Co.',
    queue: 'Food orders',
    subject: 'Pickup order',
    fields: { Customer: 'Alex Mills', Pickup: 'Today, 6:30 PM', Order: '2 margheritas · 1 garlic bread' },
    chat: [
      'Two margheritas and one garlic bread for pickup, please.',
      'When would you like to pick them up?',
      'Six thirty tonight, under Alex Mills.',
    ],
    event: 'aokie.call.ended',
    prompt: 'Both items are on today’s menu. Check the quantities and pickup time.',
    action: 'Send to kitchen',
    state: 'Sent',
    result: 'One ticket created for the kitchen. The pickup time and items are on the ticket.',
  },
];
const completed = new Set();
let current = 0;
function line(tag, text) {
  const el = document.createElement(tag);
  el.textContent = text;
  return el;
}
function selectApp(index) {
  current = index;
  const app = examples[index];
  const done = completed.has(index);
  for (const button of all('[data-app]')) {
    button.setAttribute('aria-pressed', String(Number(button.dataset.app) === index));
  }
  one('#business').textContent = app.name;
  one('#queue').textContent = app.queue;
  one('#subject').textContent = app.subject;
  one('#event').textContent = app.event;
  one('#chat').replaceChildren(...app.chat.map((text) => line('p', text)));
  one('#fields').replaceChildren(...Object.entries(app.fields).flatMap(([k, v]) => [line('dt', k), line('dd', v)]));
  one('#state').textContent = done ? app.state : 'To review';
  one('#state').classList.toggle('done', done);
  one('#review').textContent = done ? app.result : app.prompt;
  one('#action').textContent = done ? 'Next business →' : app.action;
}
for (const button of all('[data-app]')) {
  button.onclick = () => selectApp(Number(button.dataset.app));
}
one('#action').onclick = () => {
  if (completed.has(current)) selectApp((current + 1) % examples.length);
  else {
    completed.add(current);
    selectApp(current);
  }
};
one('#reset').onclick = () => {
  completed.delete(current);
  selectApp(current);
};
selectApp(0);

// One continuous recording, with scenes and captions on the audio clock.
const cues = [
  [0, 'Narrator', 'Keep your phone and your number. Pair your phone with Aokie over Bluetooth.'],
  [4.359, 'Narrator', 'When a customer calls, the receptionist in OAIY can pick up for you.'],
  [9.253, 'Caller', 'Hi, could I book a haircut for Friday morning?'],
  [12.242, 'Receptionist', 'I can send a request for Friday at ten. Does that work for you?'],
  [16.296, 'Narrator', 'The caller says yes. Aokie sends the call details to FormLogic.'],
  [20.97, 'Narrator', 'Open your SoftN app to review the request, check the transcript, and follow up.'],
];
const demo = one('#demo');
const audio = one('#narration');
// Some media backends never finish initializing when no output exists.
// Keep the page and all controls usable while narration loads.
function loadNarration() {
  if (!audio.src) audio.src = audio.dataset.src;
}
window.addEventListener('load', loadNarration, { once: true });
// Static preview servers can omit byte ranges. Only switch to a local
// object URL when the browser cannot seek the original recording.
audio.addEventListener(
  'canplay',
  async () => {
    if (location.protocol === 'file:' || (audio.seekable.length && audio.seekable.end(0) > 0)) return;
    const original = audio.src;
    try {
      const response = await fetch(original);
      if (!response.ok) return;
      const recording = await response.blob();
      if (!demo.open) {
        const local = URL.createObjectURL(recording);
        audio.addEventListener(
          'error',
          () => {
            audio.src = original;
            URL.revokeObjectURL(local);
          },
          { once: true }
        );
        audio.src = local;
      }
    } catch {
      /* Direct playback and the timed fallback are still available. */
    }
  },
  { once: true }
);
const play = one('#toggle');
const caption = one('#caption');
const sound = one('#sound');
const cc = one('#cc');
const seek = one('#seek');
const scenes = all('.scene');
const duration = Number(seek.max);
let scene = -1;
let playing = false;
let silent = false;
let elapsed = 0;
let start = 0;
let frame;
let lastProgress = 0;

function update(time) {
  elapsed = Math.min(time, duration);
  seek.value = elapsed;
  one('.time').textContent = '0:' + String(Math.floor(elapsed)).padStart(2, '0');
  const next = cues.findLastIndex((cue) => cue[0] <= elapsed);
  if (scene === next) return;
  scene = next;
  scenes.forEach((el, index) => {
    el.hidden = index !== scene;
  });
  const [, speaker, words] = cues[scene];
  caption.replaceChildren(line('b', speaker), document.createTextNode(words));
}

function tick() {
  if (!playing) return;
  // A device may leave play() pending forever, even without an error.
  // Carry on from the current caption without skipping ahead.
  if (!silent) {
    if (audio.currentTime !== elapsed) lastProgress = performance.now();
    else if (performance.now() - lastProgress > 3000) fallback();
  }
  update(silent ? (performance.now() - start) / 1000 : audio.currentTime);
  if (elapsed >= duration || (audio.ended && !silent)) {
    update(duration);
    stop();
  } else frame = requestAnimationFrame(tick);
}

function stop() {
  playing = false;
  cancelAnimationFrame(frame);
  audio.pause();
  demo.classList.add('paused');
  if (elapsed >= duration - 0.05) icon(play, 'restart', 'Replay');
  else icon(play, 'play', 'Play');
}

function fallback() {
  if (!playing || silent) return;
  silent = true;
  audio.pause();
  start = performance.now() - elapsed * 1000;
  caption.classList.remove('no-cc');
  cc.setAttribute('aria-pressed', 'true');
  sound.hidden = cc.hidden = true;
  one('#audio-status').textContent = 'Audio unavailable. The demo is playing with subtitles.';
}

function position(time) {
  lastProgress = performance.now();
  update(time);
  if (silent) start = performance.now() - time * 1000;
  else audio.currentTime = time;
}

function startDemo() {
  lastProgress = performance.now();
  if (elapsed >= duration - 0.05) position(0);
  playing = true;
  demo.classList.remove('paused');
  icon(play, 'pause', 'Pause');
  start = performance.now() - elapsed * 1000;
  if (!silent)
    audio.play().catch((error) => {
      if (error.name !== 'AbortError') fallback();
    });
  tick();
}

for (const button of all('[data-demo]')) {
  button.onclick = () => {
    if (nav.contains(button) && menu.offsetWidth) menu.focus();
    showMenu(false);
    loadNarration();
    position(0);
    demo.showModal();
    startDemo();
  };
}
demo.oncancel = stop;
demo.onclose = () => {
  if (!demo.open) stop();
};
function closeDemo() {
  stop();
  demo.close();
}
for (const dialog of [demo, gallery]) {
  dialog.onclick = (e) => {
    if (e.target !== dialog) return;
    const box = dialog.getBoundingClientRect();
    if (e.clientX < box.left || e.clientX > box.right || e.clientY < box.top || e.clientY > box.bottom) {
      if (dialog === demo) closeDemo();
      else dialog.close();
    }
  };
}
one('#close').onclick = closeDemo;
audio.onerror = fallback;
play.onclick = () => (playing ? stop() : startDemo());
seek.oninput = () => {
  position(Number(seek.value));
  if (!playing) stop();
};
sound.onclick = () => {
  audio.muted = !audio.muted;
  icon(sound, audio.muted ? 'silent' : 'audio', audio.muted ? 'Unmute' : 'Mute');
};
cc.onclick = () => {
  cc.setAttribute('aria-pressed', String(!caption.classList.toggle('no-cc')));
};
one('#open-record').onclick = () => {
  closeDemo();
  selectApp(0);
  one('#apps').scrollIntoView();
  one('[data-app="0"]').focus({ preventScroll: true });
};
document.addEventListener('visibilitychange', () => {
  if (document.hidden && demo.open) stop();
});

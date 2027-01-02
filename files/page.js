const $ = (id) => document.getElementById(id);
const demo = $('demo'), video = $('play'), strip = $('strip'), result = $('result'), win = $('win');
const calm = matchMedia('(prefers-reduced-motion: reduce)').matches;
const touch = matchMedia('(pointer: coarse)').matches;
const SPRITE = 2880 / 134; // width of the strip picture for each pixel of its height
const BASE = document.querySelector('script[src$="page.js"]').src.replace('page.js', '');

// What the window below changes, and the demo above uses.
const app = { key: 'F8', length: 60, folder: 'Videos\\clipzy', alert: true, place: 2, sound: 0, clips: [] };
const lengthText = (s) => s < 60 ? `${s} S` : s === 60 ? '1 MIN' : s === 120 ? '2 MIN' : `1:${String(s - 60).padStart(2, '0')}`;

// The demo: the strip follows the video, and the key keeps a clip.
let held = false, inSight = true, leave, close;
function follow() {
  if (!held && video.duration) {
    const now = video.currentTime / video.duration * SPRITE * strip.clientHeight;
    strip.style.backgroundPositionX = strip.clientWidth - now + 'px';
  }
  requestAnimationFrame(follow);
}
follow();
// Windows can have its animations off: then the play waits for the key and runs once.
if (calm) video.loop = false;
new IntersectionObserver(([e]) => {
  inSight = e.intersectionRatio > .4;
  if (!calm) { if (e.isIntersecting) video.play().catch(() => {}); else video.pause(); }
}, { threshold: [0, .4] }).observe(video);

const notices = document.querySelectorAll('.notice');
function alertClip() {
  clearTimeout(leave);
  const [here, away] = notices;
  for (const n of notices) {
    n.classList.remove('shown', 'at0', 'at1', 'at2', 'at3', 'at4', 'at5');
    n.classList.add('at' + app.place); n.lastElementChild.textContent = lengthText(app.length);
    void n.offsetWidth;
  }
  if (app.alert) (inSight ? here : away).classList.add('shown');
  if (app.sound) { const a = new Audio(BASE + 'saved.wav'); a.volume = app.sound / 100; a.play().catch(() => {}); }
  leave = setTimeout(() => { for (const n of notices) n.classList.remove('shown'); }, 2500);
}

function save() {
  const d = new Date(), two = (n) => String(n).padStart(2, '0');
  const name = `clipzy ${d.getFullYear()}.${two(d.getMonth() + 1)}.${two(d.getDate())} - ${two(d.getHours())}.${two(d.getMinutes())}.${two(d.getSeconds())}.mp4`;
  clearTimeout(close);
  if (calm && inSight) { video.currentTime = 0; video.play().catch(() => {}); }
  demo.classList.remove('on'); void demo.offsetWidth;
  demo.classList.add('on', 'down'); held = !calm;
  setTimeout(() => demo.classList.remove('down'), 130);
  const b = document.createElement('b'); b.textContent = name;
  result.replaceChildren(result.dataset.done + ' ', b);
  app.clips.unshift(name); listClips(); alertClip();
  close = setTimeout(() => { held = false; demo.classList.remove('on'); }, 2000);
}
$('key').addEventListener('click', save);
if (touch) result.textContent = result.dataset.tap;

// Names of the keys as clipzy writes them.
const NAMES = { ' ': 'SPACE', Enter: 'ENTER', PageUp: 'PAGE UP', PageDown: 'PAGE DOWN', ArrowUp: 'UP', ArrowDown: 'DOWN', ArrowLeft: 'LEFT', ArrowRight: 'RIGHT', CapsLock: 'CAPS LOCK', ScrollLock: 'SCROLL LOCK' };
const keyName = (e) => (e.ctrlKey ? 'CTRL + ' : '') + (e.altKey ? 'ALT + ' : '') + (e.shiftKey ? 'SHIFT + ' : '') + (e.metaKey ? 'WIN + ' : '') + (NAMES[e.key] ?? e.key.toUpperCase());
const hotkey = $('hotkey');
let waiting = false;
function setKey(name) {
  waiting = false; hotkey.classList.remove('waiting');
  app.key = name; hotkey.textContent = name; $('key').textContent = name;
  $('key').style.fontSize = name.length > 3 ? Math.max(11, 82 / name.length) + 'px' : '';
  if (!app.clips.length && !touch) result.textContent = result.dataset.key.replace('{key}', name);
  listClips();
}
hotkey.addEventListener('click', () => {
  if (touch) { const keys = ['F8', 'F9', 'F10', 'INSERT']; setKey(keys[(keys.indexOf(app.key) + 1) % keys.length]); return; }
  waiting = !waiting; hotkey.classList.toggle('waiting', waiting); hotkey.textContent = waiting ? '…' : app.key;
});
hotkey.addEventListener('blur', () => { if (waiting) setKey(app.key); });
addEventListener('keydown', (e) => {
  if (['Control', 'Alt', 'AltGraph', 'Shift', 'Meta'].includes(e.key)) { if (waiting) e.preventDefault(); return; }
  if (waiting) { e.preventDefault(); if (!e.repeat) setKey(e.key === 'Escape' ? app.key : keyName(e)); return; }
  if (e.key === 'Escape') { closeAll(); return; }
  if (!e.repeat && keyName(e) === app.key) {
    // Keys that the page needs keep working on its own buttons.
    if ((e.key === ' ' || e.key === 'Enter') && e.target.closest?.('button, a, input')) return;
    e.preventDefault(); save();
  }
});

// The window.
const fill = (input) => {
  const part = (input.value - input.min) / (input.max - input.min);
  input.style.setProperty('--p', `calc(.7em + (100% - 1.4em) * ${part})`);
};
for (const input of win.querySelectorAll('input')) { fill(input); input.addEventListener('input', () => fill(input)); }

// Length, quality and FPS wait for APPLY SETTINGS, like in clipzy.
const length = $('length'), apply = $('apply'), status = $('status');
const wanted = () => [length.value, ...[...win.querySelectorAll('.choice [aria-pressed=true]')].map((b) => b.textContent)].join();
let applied = wanted();
const changed = () => { const c = wanted() !== applied; apply.disabled = !c; apply.classList.toggle('strong', c); };
length.addEventListener('input', () => { $('length-text').textContent = lengthText(+length.value); changed(); });
const pick = (group, button) => { for (const b of group.children) b.setAttribute('aria-pressed', b === button); };
for (const group of win.querySelectorAll('.choice, #places, #monitors')) group.addEventListener('click', (e) => {
  const b = e.target.closest('button'); if (!b) return;
  pick(group, b); changed();
  if (group.id === 'places') app.place = [...group.children].indexOf(b);
});
apply.addEventListener('click', () => {
  applied = wanted(); app.length = +length.value; changed();
  status.classList.add('wait'); status.lastElementChild.textContent = 'APPLYING';
  setTimeout(() => { status.classList.remove('wait'); status.lastElementChild.textContent = 'RECORDING'; }, 700);
});

const folders = ['Videos\\clipzy', 'Desktop\\clips', 'D:\\clips'];
$('folder').addEventListener('click', () => {
  app.folder = folders[(folders.indexOf(app.folder) + 1) % folders.length];
  $('folder').firstElementChild.textContent = app.folder; $('clips-title').textContent = app.folder;
});

const devices = $('devices'), lists = { AUDIO: ['Headphones (USB Audio)', 'Speakers (Realtek Audio)', 'Monitor (HDMI Audio)'], MICROPHONE: ['Microphone (USB Audio)', 'Headset (Wireless Audio)', 'Webcam (HD Camera)'] };
for (const volume of win.querySelectorAll('.volume')) {
  const input = volume.querySelector('input'), button = volume.querySelector('button'), name = button.querySelector('i');
  input.addEventListener('input', () => { volume.querySelector('output').textContent = input.value + '%'; });
  button.addEventListener('click', (e) => {
    e.stopPropagation(); const again = devices.opener === button && !devices.hidden; closeAll(); if (again) return;
    devices.opener = button;
    devices.style.top = button.dataset.devices === 'AUDIO' ? '39.7em' : '30em';
    devices.replaceChildren(...lists[button.dataset.devices].map((d) => {
      const b = document.createElement('button'); b.type = 'button'; b.textContent = d; b.setAttribute('aria-pressed', d === name.textContent);
      b.addEventListener('click', () => { name.textContent = d; closeAll(); button.focus({ focusVisible: false }); });
      return b;
    }));
    devices.hidden = false;
  });
}

const menu = $('menu'), menuButton = $('menu-button'), shade = $('shade');
function closeAll() { menu.hidden = devices.hidden = shade.hidden = true; menuButton.setAttribute('aria-expanded', false); }
menuButton.addEventListener('click', (e) => { e.stopPropagation(); const open = menu.hidden; closeAll(); menu.hidden = !open; menuButton.setAttribute('aria-expanded', open); });
document.addEventListener('click', (e) => { if (!e.target.closest('.panel')) closeAll(); });
menu.addEventListener('click', (e) => {
  const b = e.target.closest('[data-card]'); if (!b) return;
  e.stopPropagation(); closeAll(); shade.hidden = false;
  for (const card of shade.children) card.classList.toggle('now', card.dataset.name === b.dataset.card);
  shade.querySelector('.now [data-close]').focus({ focusVisible: false, preventScroll: true });
});
shade.addEventListener('click', (e) => { if (e.target.closest('[data-close]')) closeAll(); });
for (const s of win.querySelectorAll('[role=switch]')) s.addEventListener('click', () => s.setAttribute('aria-checked', s.getAttribute('aria-checked') !== 'true'));

const canTest = () => { $('test').disabled = !app.alert && !app.sound; };
$('show').addEventListener('click', () => { app.alert = $('show').getAttribute('aria-checked') === 'true'; $('places').classList.toggle('off', !app.alert); canTest(); });
$('sound').addEventListener('input', () => { app.sound = +$('sound').value; $('sound-text').textContent = app.sound ? app.sound + '%' : 'OFF'; canTest(); });
$('test').addEventListener('click', alertClip);

function listClips() {
  const names = app.clips.length ? app.clips : [touch ? result.dataset.tap : result.dataset.empty.replace('{key}', app.key)];
  $('clips').replaceChildren(...names.map((n) => { const li = document.createElement('li'); li.textContent = n; return li; }));
}
listClips();

// The warning of Windows, to try before the real one.
const box = $('box'), boxText = $('box-text'), first = boxText.textContent, moreText = $('more').textContent;
let ended = false;
function restart() { ended = false; boxText.textContent = first; $('more').textContent = moreText; $('more').hidden = $('dont').hidden = false; $('run').hidden = $('box-app').hidden = true; }
function end(text) { ended = true; boxText.textContent = text; $('run').hidden = $('dont').hidden = $('box-app').hidden = true; $('more').hidden = false; $('more').textContent = box.dataset.again; }
$('more').addEventListener('click', () => { if (ended) { restart(); return; } $('more').hidden = true; $('run').hidden = $('box-app').hidden = false; $('run').focus({ focusVisible: false }); });
$('run').addEventListener('click', () => end(box.dataset.open));
$('dont').addEventListener('click', () => end(box.dataset.no));

// The page stays open while it downloads: a good moment for the coffee, and never before.
$('get').addEventListener('click', () => { $('meta').hidden = true; $('thanks').hidden = false; });

// On a phone the program is of no use, so the button sends the page to the PC.
if (/Android|iPhone|iPad|iPod/.test(navigator.userAgent)) {
  const send = $('send'), label = send.textContent;
  $('get').hidden = true; send.hidden = false; $('meta').textContent = $('meta').dataset.phone;
  send.addEventListener('click', async () => {
    const url = location.origin + location.pathname;
    try {
      if (navigator.share) await navigator.share({ title: document.title, url });
      else { await navigator.clipboard.writeText(url); send.textContent = send.dataset.sent; setTimeout(() => { send.textContent = label; }, 2000); }
    } catch {}
  });
}

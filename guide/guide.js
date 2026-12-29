/* Stambha install guide: shared chrome, saved answers, the pillar, and each page's one moment. */
(() => {
document.documentElement.classList.add('js');
const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
const $ = (s, r = document) => r.querySelector(s), $$ = (s, r = document) => [...r.querySelectorAll(s)];
const body = document.body, page = body.dataset.page, stage = +(body.dataset.stage || 0);
const RELEASES = 'https://github.com/garvitsurana271/stambha/releases/latest';
const DISCORD = 'https://discord.gg/M66z9fPJy5';

/* ---------- saved answers ---------- */
const KEY = 'stambha-guide';
let A = {};
try { A = JSON.parse(localStorage.getItem(KEY) || '{}') || {}; } catch { A = {}; }
// keep only known answers: the saved values are later used as keys and labels
const OK = { form: /^(laptop|desktop)$/, brand: /^[a-z]+$/, gpu: /^[a-z0-9-]+$/, ram: /^(lt8|8|12|16|32)$/, net: /^(ethernet|wifi|phone|none)$/, wifi: /^[a-z0-9-]+$/, os: /^(windows|linux)$/, stick: /^(offline|online)$/ };
for (const k of Object.keys(A)) if (!OK[k] || typeof A[k] !== 'string' || !OK[k].test(A[k])) delete A[k];
const save = () => { try { localStorage.setItem(KEY, JSON.stringify(A)); } catch {} };
window.StambhaGuide = { get: () => A, set: (k, v) => { A[k] = v; save(); }, reset: () => { A = {}; save(); } };

const STAGES = [
  { href: 'check.html', name: 'Check', sub: 'Will my PC work?' },
  { href: 'prepare.html', name: 'Prepare', sub: 'Space and one setting' },
  { href: 'stick.html', name: 'Make the stick', sub: 'On Windows or Linux' },
  { href: 'install.html', name: 'Install', sub: 'About an hour' },
];

const BRANDS = {
  asus: { name: 'ASUS', boot: { laptop: 'Esc', desktop: 'F8' }, gpu: 'Open <b>Armoury Crate</b> → <b>GPU Mode</b> → <b>Ultimate</b>. (In G-Helper: <b>Ultimate</b>.)' },
  lenovo: { name: 'Lenovo', boot: 'F12', bootNote: 'Some laptops need Fn+F12. IdeaPads also have a tiny Novo button.', gpu: 'Open <b>Lenovo Vantage</b> or <b>Legion Space</b> and turn <b>Hybrid Mode</b> off.' },
  hp: { name: 'HP', boot: 'F9', bootNote: 'Or tap Esc, then F9.', fw: 'F10', gpu: 'Open <b>OMEN Gaming Hub</b> → <b>Graphics switcher</b> → <b>Discrete</b>.' },
  dell: { name: 'Dell or Alienware', boot: 'F12', gpu: 'In the firmware settings, turn <b>Hybrid Graphics</b> or <b>Advanced Optimus</b> off.' },
  msi: { name: 'MSI', boot: 'F11', gpu: 'Open <b>MSI Center</b> → <b>GPU switch</b> → <b>Discrete Graphics Mode</b>.' },
  acer: { name: 'Acer', boot: 'F12', gpu: 'Open <b>PredatorSense</b> or <b>NitroSense</b> → <b>GPU mode</b> → <b>Discrete</b>, on models that have it.' },
  gigabyte: { name: 'Gigabyte', boot: 'F12' },
  asrock: { name: 'ASRock', boot: 'F11' },
  other: { name: 'another brand', boot: 'F12', bootNote: 'F12 on most PCs. If it does nothing, try F11, F8 or Esc, or use the Windows way below.' },
};
const bootKey = () => { const b = BRANDS[A.brand]; if (!b) return null; return typeof b.boot === 'string' ? b.boot : b.boot[A.form || 'laptop']; };

const GPUS = {
  'nv-new': { s: 'w', label: 'NVIDIA GTX 16 or RTX 20 to 50', short: 'NVIDIA', text: "Stambha's best-supported graphics, with its own Metal driver." },
  'amd-rx67': { s: 'w', label: 'AMD Radeon RX 6000 or 7000', short: 'Radeon RX 6000/7000', text: 'They run macOS, but some apps may draw wrong. The RX 6500 XT can stay on a black screen with only the pointer.' },
  'intel-igpu': { s: 'x', label: 'Intel Iris Xe or UHD, built in', short: 'Intel built-in', text: "Experimental. Reaches the desktop, slower than a graphics card, and some apps may draw wrong. Core Ultra 200V (Lunar Lake) and newer don't reach a usable desktop yet." },
  'amd-apu': { s: 'x', label: 'AMD Radeon built into a Ryzen', short: 'Ryzen built-in', text: 'Experimental. Some reach the desktop since 0.6.6, others stop at a black screen. Try it and send a log either way.' },
  'amd-rx9': { s: 'w', label: 'AMD Radeon RX 9000', short: 'Radeon RX 9000', text: 'They run macOS, but some apps may draw wrong.' },
  'amd-old': { s: 'n', label: 'AMD Radeon RX 400 or 500', short: 'Radeon RX 400/500', text: "These cards lack a graphics feature macOS needs, so they can't run it." },
  'nv-old': { s: 'n', label: 'NVIDIA older than GTX 16', short: 'older NVIDIA', text: "GTX 10 series and older can't run it." },
  other: { s: 'u', label: 'Something else', short: 'other graphics', text: 'Not on the list yet (for example Intel Arc, or Radeon RX 5000 and Vega). Ask in #help with your model before you start.' },
};
const WIFI = {
  works: [['rtl8852ce', 'Realtek RTL8852CE'], ['ax201', 'Intel AX201'], ['ax211', 'Intel AX211'], ['mt7922', 'MediaTek MT7922 / AMD RZ616'], ['mt7921', 'MediaTek MT7921']],
  exp: [['ax200', 'Intel AX200'], ['ax210', 'Intel AX210'], ['be200', 'Intel BE200'], ['be201', 'Intel BE201'], ['mt7902', 'MediaTek MT7902'], ['mt7920', 'MediaTek MT7920'], ['mt7925', 'MediaTek MT7925'], ['rtl8822ce', 'Realtek RTL8822CE'], ['rtl8821ce', 'Realtek RTL8821CE'], ['rtl8852be', 'Realtek RTL8852BE'], ['bcm4350', 'Broadcom BCM4350 (Dell DW1820A)']],
  none: [['intel-old', 'Intel older than AX200 (3165, 8260, 9260…)'], ['bcm-other', 'Another Broadcom card'], ['unknown', "I don't know"]],
};
const wifiOf = id => { for (const g of ['works', 'exp', 'none']) { const f = WIFI[g].find(w => w[0] === id); if (f) return { g, name: f[1] }; } return null; };
window.StambhaData = { GPUS, WIFI, BRANDS, wifiOf };

/* ---------- shared chrome ---------- */
const icon = 'stambha-icon.svg';
const navItems = [['index.html', 'Guide', 'guide'], ['help.html', 'Help', 'help'], ['update.html', 'Update', 'update'], ['reference.html', 'Reference', 'reference']];
const top = document.createElement('header');
top.className = 'top'; top.style.viewTransitionName = 'topbar';
top.innerHTML = `<a class="mark" href="../" aria-label="Stambha, main site"><img src="${icon}" alt="">Stambha</a><a class="mark-sub" href="index.html">Install guide</a>
<nav class="nav" aria-label="Guide">${navItems.map(([h, t, id]) => `<a href="${h}" class="${id === 'update' || id === 'reference' ? 'hide-s' : ''}"${(page === id || (id === 'guide' && stage)) ? ' aria-current="page"' : ''}>${t}</a>`).join('')}
<a class="btn btn-hot" href="${RELEASES}">Download</a></nav>`;
body.prepend(top);
const skip = document.createElement('a'); skip.className = 'skip'; skip.href = '#main'; skip.textContent = 'Skip to the guide'; body.prepend(skip);

const foot = document.createElement('footer');
foot.className = 'foot';
foot.innerHTML = `<span class="deva" lang="sa">स्तम्भ</span>
<nav aria-label="More">${STAGES.map((s, i) => `<a href="${s.href}">${i + 1}. ${s.name}</a>`).join('')}<a href="help.html">Something went wrong?</a><a href="update.html">Update Stambha</a><a href="reference.html">Reference</a><a href="${DISCORD}">Discord</a><a href="https://github.com/garvitsurana271/stambha">GitHub</a><a href="../support/">Support</a></nav>
<span>Free and open source. Contains no Apple software. Experimental: back up what you care about.</span>`;
body.append(foot);

/* ---------- the pillar: the site's Ashoka-pillar profile, four parts, one per stage ---------- */
const P = [[0,0],[.62,0],[.62,.16],[.42,.22],[.36,.34],[.29,5.3],[.33,5.36],[.3,5.42],[.38,5.5],[.62,5.62],[.78,5.76],[.74,5.84],[.5,5.98],[.38,6.18],[.34,6.3],[.6,6.34],[.62,6.66],[.36,6.7],[.5,6.86],[.56,7.08],[.48,7.32],[.3,7.5],[0,7.56]];
const W = 160, H = 760, X = r => 80 + r * 100, Y = y => 758 - y * 100;
const outline = (() => { const right = P.map(([r, y]) => `${X(r).toFixed(1)},${Y(y).toFixed(1)}`); const left = P.slice().reverse().map(([r, y]) => `${X(-r).toFixed(1)},${Y(y).toFixed(1)}`); return 'M' + right.concat(left).join('L') + 'Z'; })();
const LEVELS = [0, .34, 5.42, 6.34, 7.56].map(Y);           // bottom of plinth … top of crown
const JOINTS = [[.34, .36], [5.42, .3], [6.34, .6]];
const MID = [741, 470, 170, 63].map(y => y / H * 100);       // label heights, in % of the pillar
let uid = 0;
function pillar(el, cur, mode) {
  const id = 'p' + (++uid);
  const doneTo = cur > 1 ? LEVELS[cur - 1] : LEVELS[0];
  el.innerHTML = `<div class="pillar-wrap"><svg class="pillar" viewBox="0 0 ${W} ${H}" aria-hidden="true" style="aspect-ratio:${W}/${H}">
  <defs><linearGradient id="${id}g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#FFD27A"/><stop offset="1" stop-color="#F07A28"/></linearGradient>
  <clipPath id="${id}d"><rect x="0" width="${W}" y="${mode === 'build' ? H : doneTo}" height="${H}"/></clipPath>
  <clipPath id="${id}n"><rect x="0" width="${W}" y="${doneTo}" height="0"/></clipPath>
  <clipPath id="${id}f"><rect x="0" width="${W}" y="${mode === 'build' ? LEVELS[4] : (cur ? LEVELS[cur] : H)}" height="${H}"/></clipPath></defs>
  <path class="ghost" d="${outline}"/>
  ${JOINTS.map(([y, r]) => `<line class="joint ghostj" x1="${X(-r)}" x2="${X(r)}" y1="${Y(y)}" y2="${Y(y)}"/>`).join('')}
  <path d="${outline}" fill="url(#${id}g)" clip-path="url(#${id}d)"/>
  <filter id="${id}b" x="-50%" y="-10%" width="200%" height="120%"><feGaussianBlur stdDeviation="9"/></filter>
  <g class="halo" clip-path="url(#${id}n)"><path d="${outline}" fill="none" stroke="#FFB45A" stroke-width="16" filter="url(#${id}b)"/></g>
  <g class="now"><path d="${outline}" fill="#FF7A1A" clip-path="url(#${id}n)"/></g>
  <clipPath id="${id}o"><path d="${outline}"/></clipPath>
  <linearGradient id="${id}s" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fff" stop-opacity="0"/><stop offset=".5" stop-color="#FFF6DD" stop-opacity=".75"/><stop offset="1" stop-color="#fff" stop-opacity="0"/></linearGradient>
  <g clip-path="url(#${id}o)"><g clip-path="url(#${id}f)"><rect class="sheen" x="0" y="0" width="${W}" height="140" fill="url(#${id}s)"/></g></g>
  ${JOINTS.map(([y, r]) => `<line class="joint" x1="${X(-r)}" x2="${X(r)}" y1="${Y(y)}" y2="${Y(y)}"/>`).join('')}
  </svg><ol class="stops">${STAGES.map((s, i) => `<li data-i="${i + 1}" class="${mode === 'build' ? '' : (i + 1 < cur ? 'done' : i + 1 === cur ? 'cur' : '')}" style="top:${MID[i]}%"><a href="${s.href}"${i + 1 === cur ? ' aria-current="step"' : ''}>${s.name}<small>${i + 1 < cur && mode !== 'build' ? 'Done' : s.sub}</small></a></li>`).join('')}</ol></div>`;
  const svg = $('svg', el), wrap = $('.pillar-wrap', el);
  const setW = () => wrap.style.setProperty('--pw', svg.getBoundingClientRect().width + 'px');
  setW(); addEventListener('resize', setW);
  const done = $(`#${id}d rect`, el), now = $(`#${id}n rect`, el);
  const tween = (ms, delay, fn) => new Promise(res => {
    if (reduce) { fn(1); return res(); }
    let t0; const f = t => { t0 ??= t; const k = Math.min(1, Math.max(0, (t - t0 - delay) / ms)); fn(1 - Math.pow(1 - k, 3)); k < 1 ? requestAnimationFrame(f) : res(); };
    requestAnimationFrame(f);
  });
  if (mode === 'build') {
    // the start page: the whole pillar rises once, each stage name lighting as the gold passes it
    const lis = $$('.stops li', el);
    tween(2600, 350, k => {
      const y = H - (H - LEVELS[4]) * k; done.setAttribute('y', y);
      lis.forEach((li, i) => li.classList.toggle('cur', y <= LEVELS[i + 1] + 2));
    });
  } else if (cur) {
    // a stage page: the part for this stage fills, in saffron, on arrival
    const from = doneTo, to = LEVELS[cur];
    tween(1100, 250, k => { const y = from - (from - to) * k; now.setAttribute('y', y); now.setAttribute('height', from - y); });
  }
}

/* rail + small-screen progress on stage pages, rail with links on the side pages */
const shell = $('.shell');
if (shell) {
  const rail = document.createElement('aside');
  rail.className = 'rail'; rail.setAttribute('aria-label', 'Your progress');
  shell.prepend(rail);
  const holder = document.createElement('div'); holder.className = 'rail-pillar'; rail.append(holder);
  pillar(holder, stage, 'rail');
  const rf = document.createElement('nav'); rf.className = 'rail-foot'; rf.setAttribute('aria-label', 'Beside the steps');
  rf.innerHTML = [['help.html', 'Something went wrong?', 'help'], ['update.html', 'Update Stambha', 'update'], ['reference.html', 'Hardware, options and FAQ', 'reference']].map(([h, t, id]) => `<a href="${h}"${page === id ? ' aria-current="page"' : ''}>${t}</a>`).join('');
  rail.append(rf);
  if (stage) {
    const m = document.createElement('div'); m.className = 'mprog';
    m.innerHTML = `<span>Step ${stage} of 4: <b>${STAGES[stage - 1].name}</b></span><span class="bars" aria-hidden="true">${STAGES.map((_, i) => `<i class="${i + 1 < stage ? 'on' : i + 1 === stage ? 'cur' : ''}"></i>`).join('')}</span>`;
    top.after(m);
  }
}
const hero = $('[data-pillar="build"]');
if (hero) pillar(hero, 4, 'build');

/* ---------- tailoring: show only what applies, once the check is done ---------- */
const answered = !!(A.gpu && A.form);
const IF = {
  'laptop-nvidia': () => !answered || (A.form === 'laptop' && A.gpu === 'nv-new'),
  'wifi-install': () => !A.net || A.net === 'wifi',
  'phone': () => !A.net || A.net === 'phone',
  'igpu': () => !A.gpu || A.gpu === 'intel-igpu' || A.gpu === 'amd-apu',
  'hp': () => !A.brand || A.brand === 'hp',
  'asus-desktop': () => !A.brand || (A.brand === 'asus' && A.form === 'desktop') || A.brand === 'other',
};
const applyTailor = () => {
  $$('[data-if]').forEach(el => { el.hidden = !(IF[el.dataset.if] || (() => true))(); });
  const b = BRANDS[A.brand], key = bootKey();
  $$('[data-fill="boot-key"]').forEach(el => el.textContent = key || 'F12');
  $$('[data-fill="brand"]').forEach(el => el.textContent = b ? b.name : 'your PC');
  $$('[data-fill="boot-note"]').forEach(el => { el.textContent = (b && b.bootNote) || ''; el.hidden = !(b && b.bootNote); });
  $$('[data-fill="fw-key"]').forEach(el => el.textContent = (b && b.fw) || 'F2 or Del');
  $$('[data-fill="gpu-mode"]').forEach(el => el.innerHTML = (b && b.gpu) || 'Look in your laptop\'s own control app, or in its firmware settings, for a <b>GPU mode</b>, <b>MUX switch</b> or <b>discrete only</b> setting.');
  $$('[data-boot-row]').forEach(tr => {
    const [br, form] = tr.dataset.bootRow.split(':');
    tr.classList.toggle('you', br === A.brand && (!form || form === (A.form || 'laptop')));
  });
  $$('.tasks').forEach(ol => { let i = 0; $$(':scope > .task', ol).forEach(t => { if (!t.hidden) $('.n', t).textContent = ++i; }); });
  $$('[data-gpu-row]').forEach(tr => tr.classList.toggle('you', tr.dataset.gpuRow === A.brand));
  const t = $('.tailor');
  if (t) {
    if (answered) {
      const bits = [b ? `${b.name} ${A.form}` : A.form, GPUS[A.gpu]?.short, A.net === 'wifi' ? (wifiOf(A.wifi)?.name || 'Wi-Fi') : ({ ethernet: 'Ethernet', phone: 'phone over USB', none: 'no internet' })[A.net]].filter(Boolean);
      t.innerHTML = `<span>Shown for your PC:</span>${bits.map(x => `<span class="tag">${x}</span>`).join('')}<a href="check.html">Change answers</a>`;
    } else {
      t.innerHTML = `<span>Showing every case. <a href="check.html">Do the check</a> and this page shows only what applies to your PC.</span>`;
    }
  }
};
applyTailor();
window.StambhaTailor = applyTailor;

/* ---------- copy buttons ---------- */
$$('.cmd button').forEach(b => b.addEventListener('click', async () => {
  const text = b.previousElementSibling.textContent.trim();
  try { await navigator.clipboard.writeText(text); } catch {
    const r = document.createRange(); r.selectNodeContents(b.previousElementSibling); getSelection().removeAllRanges(); getSelection().addRange(r); document.execCommand('copy');
  }
  b.textContent = 'Copied'; b.classList.add('copied');
  setTimeout(() => { b.textContent = 'Copy'; b.classList.remove('copied'); }, 1800);
}));

/* ---------- Windows | Linux ---------- */
const setOS = os => {
  document.documentElement.dataset.os = os; A.os = os; save();
  $$('.switch button').forEach(b => b.setAttribute('aria-pressed', b.dataset.os === os));
  document.dispatchEvent(new CustomEvent('os', { detail: os }));
};
if ($('.switch')) { setOS(A.os || 'windows'); $$('.switch button').forEach(b => b.addEventListener('click', () => setOS(b.dataset.os))); }
else document.documentElement.dataset.os = A.os || 'windows';

/* ---------- accordions (help) ---------- */
$$('.fix > button').forEach(b => b.addEventListener('click', () => {
  const open = b.getAttribute('aria-expanded') !== 'true';
  b.setAttribute('aria-expanded', open); b.parentElement.classList.toggle('open', open);
}));
if (location.hash) { const f = $(location.hash); if (f && f.classList.contains('fix')) { f.classList.add('open'); $('button', f).setAttribute('aria-expanded', 'true'); } }

/* ---------- page moments ---------- */
const PAGES = window.StambhaPages || {};
if (PAGES[page]) PAGES[page]({ A, save, reduce, $, $$, applyTailor });
})();

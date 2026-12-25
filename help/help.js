// The page a phone opens from the picture on a stopped start's screen. The facts are after the # of the link, which no
// browser sends to a server; they leave the phone only at a tap on Send.
export const SERVER = 'https://stambha-report.stambha-report.workers.dev/v1/problem';
/** The newest release: a stop of an older one is first answered with an update. */
export const LATEST = '0.6.7';

/** The facts of a link's part after the #. */
export function facts(hash) {
  const said = new URLSearchParams(hash.replace(/^#/, ''));
  const get = (name, most) => (said.get(name) ?? '').replace(/[\u0000-\u001f\u007f]/g, ' ').slice(0, most).trim();
  const gpus = get('g', 40).split(',').filter((id) => /^[0-9a-f]{4}:[0-9a-f]{4}$/.test(id));
  return {
    code: /^[A-HJ-NP-Z2-9]{2}-[A-HJ-NP-Z2-9]{4}$/.test(get('c', 7)) ? get('c', 7) : '',
    version: get('v', 20), gpus, cpu: get('u', 12), memory: get('m', 5), pc: get('p', 40), step: get('s', 30), reason: get('r', 230),
  };
}

/** Whether version `a` is older than `b`; one with letters after its numbers comes before the plain one. */
export function older(a, b) {
  const parts = (v) => /^(\d+)\.(\d+)\.(\d+)(.*)$/.exec(v);
  const [x, y] = [parts(a), parts(b)];
  if (!x || !y) return false;
  for (const i of [1, 2, 3]) if (+x[i] !== +y[i]) return +x[i] < +y[i];
  return x[4] !== '' && y[4] === '';
}

/** What a graphics chip is to Stambha: 'yes', 'no' or 'unknown', with its maker. */
export function graphics(id) {
  const [vendor, device] = id.split(':').map((half) => parseInt(half, 16));
  if (vendor === 0x10de) return { maker: 'NVIDIA', runs: device >= 0x1e00 ? 'yes' : 'no' };
  if (vendor === 0x1002) {
    // Radeon HD, R5 to R9 and RX 400 and 500 came before Vega.
    const old = (device >= 0x6600 && device < 0x6860) || (device >= 0x67a0 && device < 0x6860) || (device >= 0x9800 && device < 0x9900) || device === 0x7300;
    return { maker: 'AMD', runs: old || (device >= 0x6980 && device < 0x69a0) ? 'no' : 'yes' };
  }
  if (vendor === 0x8086) return { maker: 'Intel', runs: 'unknown' };
  return { maker: '', runs: 'unknown' };
}

const AGAIN = 'Turn the PC off fully, then start it again.';
const SEND = 'If it stops here again, send the report below.';
const HELP = [
  [/without a GPU|needs a GPU/, (is) => {
    const all = is.gpus.map(graphics);
    const [good, bad] = [all.some((g) => g.runs === 'yes'), all.length > 0 && all.every((g) => g.runs === 'no')];
    if (bad) return ['This graphics card is too old for Stambha', ['macOS needs an NVIDIA GTX 16 or RTX card, an AMD RX Vega, RX 5000 or newer, or Intel graphics from 2015 or later.', 'Another card in this PC would work. Nothing on the PC was changed.']];
    const steps = [AGAIN];
    if (all.length > 1) steps.push('On a laptop with two graphics chips, open the BIOS setup or the maker’s app and choose the dedicated one only (it may be called MUX, Discrete or Ultimate).');
    else if (all.some((g) => g.maker === 'Intel')) steps.push('If the PC also has an NVIDIA or AMD card, plug the screen into that card.');
    else steps.push('Plug the screen into the graphics card itself, with one screen only.');
    return [good ? 'The graphics card did not start' : 'The graphics did not start', [...steps, SEND]];
  }],
  [/GPU stopped answering|a GPU call|GPU task ended|graphics card stopped|lost while macOS ran/, () => ['The graphics card stopped answering', [AGAIN, 'If you raised the card’s speed or lowered its voltage, set it back to normal first.', SEND]]],
  [/storage target refused|storage check failed|host storage|no usable disk/, () => ['The disk for macOS could not be used', ['Open the BIOS setup and set the disk mode to AHCI. It may say RAID or Intel RST now.', 'If Windows is on this PC, look up how to change this setting safely first, or Windows may not start.', SEND]]],
  [/restore source|boot bundle|stored image has no boot/, () => ['Files on the USB stick are damaged', ['Plug the stick into a computer with Stambha and choose Repair.', 'If it stops here again, make the stick again. Use another stick if you have one.']]],
  [/Preboot volume|NOR partition|NOR sector|machine.state/, () => ['macOS’s start-up files could not be read', [AGAIN, 'If it stops here again, plug the stick into a computer with Stambha and choose Repair.', SEND]]],
  [/of RAM free/, (is) => ['This PC does not have enough free memory', ['macOS needs a PC with 8 GB of memory or more.' + (is.memory ? ` This PC has ${is.memory} GB.` : ''), ...(+is.memory && +is.memory < 7 ? ['More memory in this PC would fix it.'] : [AGAIN, SEND])]]],
  [/IOMMU unit the firmware left on/, () => ['A protection setting is in the way', ['Open the BIOS setup and turn off Kernel DMA Protection (it may say pre-boot DMA protection).', 'Then start again.', SEND]]],
  [/macOS was not updated/, () => ['macOS was not updated', ['Nothing was changed. Your macOS is as it was.', AGAIN, SEND]]],
  [/no memory|firmware has no|memory map|out of memory|RAM-backed/, (is) => ['There was not enough memory', [AGAIN, ...(+is.memory && +is.memory < 8 ? ['Stambha needs 8 GB of memory. This PC has ' + is.memory + ' GB.'] : ['A BIOS update from the PC’s maker often helps with this.']), SEND]]],
  [/needs a network|signing server/, () => ['The PC has no internet', ['Plug in a network cable, or choose your Wi-Fi in Stambha’s start menu.', 'Then start again. The install goes on where it stopped.']]],
  [/macOS panicked/, () => ['macOS itself stopped', [AGAIN, SEND]]],
  [/Linux environment|Linux clock/, () => ['A part of this PC did not start', [AGAIN, 'Unplug USB devices you don’t need, except the keyboard and the stick.', SEND]]],
  [/power off|soft-off/, () => ['The PC did not turn itself off', ['Hold the power button until it turns off. Nothing is lost.']]],
];

/** What to say about a stop: a title and steps. */
export function help(is) {
  const found = HELP.find(([says]) => says.test(is.reason));
  const [title, steps] = found ? found[1](is) : ['macOS could not start', [AGAIN, SEND]];
  if (older(is.version, LATEST)) return { title, steps: [`Update the stick first: this one has ${is.version}, and ${LATEST} is out.`, ...steps] };
  return { title, steps };
}

/** What Send sends, as the page lists it. */
export function shown(is) {
  return [['Report', is.code], ['Stambha', is.version], ['PC', is.pc], ['Graphics', is.gpus.join(', ')], ['Processor', is.cpu], ['Memory', is.memory && is.memory + ' GB'], ['Step', is.step], ['Reason', is.reason]].filter(([, value]) => value);
}

function run(document, location) {
  const at = (id) => document.getElementById(id);
  const is = facts(location.hash);
  if (!is.reason && !is.code) return;
  const said = help(is);
  document.title = said.title + ' · Stambha';
  at('title').textContent = said.title;
  at('steps').replaceChildren(...said.steps.map((step) => Object.assign(document.createElement('li'), { textContent: step })));
  at('facts').replaceChildren(...shown(is).flatMap(([name, value]) => [Object.assign(document.createElement('dt'), { textContent: name }), Object.assign(document.createElement('dd'), { textContent: value })]));
  at('report').hidden = !is.code;
  at('send').onclick = async () => {
    const [button, state] = [at('send'), at('state')];
    button.disabled = true;
    button.textContent = 'Sending…';
    try {
      const answer = await fetch(SERVER, { method: 'POST', body: location.hash.slice(1), headers: { 'content-type': 'text/plain' } });
      if (!answer.ok) throw new Error(String(answer.status));
      button.hidden = true;
      state.textContent = `Sent. This is report ${is.code}. If you ask for help on Discord, give this code.`;
    } catch {
      button.disabled = false;
      button.textContent = 'Try again';
      state.textContent = 'It could not be sent. Check the phone’s internet.';
    }
  };
}
if (typeof document !== 'undefined') {
  run(document, location);
  addEventListener('hashchange', () => location.reload());
}

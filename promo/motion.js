'use strict';
/* Aether launch film — 1920×1080 · 30 fps · 67.5 s. Deterministic: every frame is a pure function of t. */
(() => {
const W = 1920, H = 1080, FPS = 30, DUR = 67.5;
const g = document.getElementById('c').getContext('2d');
const SERIF = "'Newsreader','New York',Georgia,serif";
const SANS = "'Inter',-apple-system,sans-serif";
const MONO = "'JetBrains Mono','SFMono-Regular',Menlo,monospace";
const C = {
  paper: '#F5F2EB', card: '#FAF8F3', edge: '#ECE7DA', hair: '#DDD5C6', hair2: '#C7BDA9',
  ink: '#191918', body: '#4A4842', meta: '#7A756B', clay: '#D97757', clayD: '#B85A3A', sage: '#4A7C59',
  stone: '#8E887D', stoneL: '#B5AEA0', bar: '#B0A99B',
  obs: '#171614', cream: '#F4F1EA', dmute: '#A8A297', dhair: '#2C2A26', dcard: '#1E1D1A', dstroke: '#33302A', sageL: '#76B088',
};
const ACTS = [0, 9.834, 23.557, 40.107, 61.311, DUR];   // act boundaries, locked to master_audio_sorigyeol.m4a
const LM = 104, RM = 1816;                                 // x-safe margins

/* ── math & time ─────────────────────────────────────────────────────────── */
let t = 0;
const clamp = (x, a = 0, b = 1) => Math.min(b, Math.max(a, x));
const lerp = (a, b, u) => a + (b - a) * u;
const eo = u => 1 - Math.pow(1 - clamp(u), 4);                       // quartic ease-out
const eio = u => { u = clamp(u); return u < .5 ? 4 * u * u * u : 1 - Math.pow(-2 * u + 2, 3) / 2; };
const spring = u => { u = clamp(u); return 1 - Math.exp(-6 * u) * Math.cos(8 * u) * (1 - u); };
const L = (s, d = .4) => clamp((t - s) / d);                          // linear progress from time s
const P = (s, d = .7) => eo((t - s) / d);                             // eased progress from time s
const hex = h => [1, 3, 5].map(i => parseInt(h.slice(i, i + 2), 16));
const mix = (a, b, u) => { const A = hex(a), B = hex(b); return `rgb(${A.map((v, i) => Math.round(lerp(v, B[i], clamp(u)))).join(',')})`; };

/* ── drawing primitives ──────────────────────────────────────────────────── */
function A(alpha, fn) { if (alpha <= .004) return; g.save(); g.globalAlpha *= clamp(alpha); fn(); g.restore(); }
function setFont(o) {
  g.font = `${o.i ? 'italic ' : ''}${o.w || 400} ${o.s || 16}px ${o.f || SANS}`;
  g.letterSpacing = (o.ls || 0) + 'px';
}
function T(s, x, y, o = {}) {
  setFont(o); g.textAlign = o.a || 'left'; g.textBaseline = o.b || 'alphabetic'; g.fillStyle = o.c || C.ink; g.fillText(s, x, y);
}
const TW = (s, o) => { setFont(o); return g.measureText(s).width - (o.ls || 0); };
/* Rich single-line text: segs = [[text, overrides], …]; returns total width. */
function R(segs, x, y, o = {}) {
  const ws = segs.map(([s, ov]) => { setFont({ ...o, ...ov }); return g.measureText(s).width; });
  const tot = ws.reduce((a, b) => a + b, 0);
  let cx = o.a === 'center' ? x - tot / 2 : o.a === 'right' ? x - tot : x;
  segs.forEach(([s, ov], i) => { T(s, cx, y, { ...o, ...ov, a: 'left' }); cx += ws[i]; });
  return tot;
}
/* Masked baseline reveal: text rises from behind a clip rect. */
function rise(p, y, size, fn) {
  if (p <= 0) return;
  g.save(); g.beginPath(); g.rect(0, y - size * 1.02, W, size * 1.36); g.clip();
  g.translate(0, (1 - p) * size * .95); g.globalAlpha *= clamp(p * 1.8); fn(); g.restore();
}
function rr(x, y, w, h, r, fill, stroke, lw = 1, dash) {
  g.beginPath(); g.roundRect(x, y, w, h, r);
  if (fill) { g.fillStyle = fill; g.fill(); }
  if (stroke) { g.strokeStyle = stroke; g.lineWidth = lw; g.setLineDash(dash || []); g.stroke(); g.setLineDash([]); }
}
function line(x1, y1, x2, y2, c, lw = 1, p = 1, dash) {
  if (p <= 0) return;
  g.beginPath(); g.moveTo(x1, y1); g.lineTo(lerp(x1, x2, p), lerp(y1, y2, p));
  g.strokeStyle = c; g.lineWidth = lw; g.lineCap = 'butt'; g.setLineDash(dash || []); g.stroke(); g.setLineDash([]);
}
/* Progressive polyline; returns the pen tip so arrowheads / travelling dots can follow it. */
function poly(pts, p, c, lw = 1.5, dash) {
  const lens = pts.slice(1).map((q, i) => Math.hypot(q[0] - pts[i][0], q[1] - pts[i][1]));
  let rem = lens.reduce((a, b) => a + b, 0) * clamp(p), tip = pts[0], dir = [1, 0];
  g.beginPath(); g.moveTo(pts[0][0], pts[0][1]);
  for (let i = 0; i < lens.length && rem > 0; i++) {
    const u = Math.min(1, rem / lens[i]); rem -= lens[i];
    tip = [lerp(pts[i][0], pts[i + 1][0], u), lerp(pts[i][1], pts[i + 1][1], u)];
    dir = [(pts[i + 1][0] - pts[i][0]) / lens[i], (pts[i + 1][1] - pts[i][1]) / lens[i]];
    g.lineTo(tip[0], tip[1]);
  }
  g.strokeStyle = c; g.lineWidth = lw; g.lineJoin = 'round'; g.setLineDash(dash || []); g.stroke(); g.setLineDash([]);
  return { tip, dir };
}
function head(tip, dir, c, s = 7) {
  const [x, y] = tip, [dx, dy] = dir;
  g.beginPath(); g.moveTo(x + dx * s, y + dy * s); g.lineTo(x - dy * s * .62, y + dx * s * .62); g.lineTo(x + dy * s * .62, y - dx * s * .62); g.closePath();
  g.fillStyle = c; g.fill();
}
function arrow(pts, p, c, lw = 1.5, dash) { if (p <= 0) return; const e = poly(pts, p, c, lw, dash); if (p > .05) head(e.tip, e.dir, c); }
function dot(x, y, r, c) { g.beginPath(); g.arc(x, y, r, 0, 7); g.fillStyle = c; g.fill(); }
function check(x, y, s, c, lw = 2, p = 1) { g.lineCap = 'round'; poly([[x - s * .5, y], [x - s * .12, y + s * .38], [x + s * .55, y - s * .42]], p, c, lw); g.lineCap = 'butt'; }
function cross(x, y, s, c, lw = 2) { line(x - s, y - s, x + s, y + s, c, lw); line(x - s, y + s, x + s, y - s, c, lw); }
/* 4-point celestial astroid star (Byeolchae family signature). */
function star4(cx, cy, r, fill) {
  const c = r * .24;
  g.beginPath();
  g.moveTo(cx, cy - r);
  g.bezierCurveTo(cx + r * .07, cy - c, cx + c, cy - r * .07, cx + r, cy);
  g.bezierCurveTo(cx + c, cy + r * .07, cx + r * .07, cy + c, cx, cy + r);
  g.bezierCurveTo(cx - r * .07, cy + c, cx - c, cy + r * .07, cx - r, cy);
  g.bezierCurveTo(cx - c, cy - r * .07, cx - r * .07, cy - c, cx, cy - r);
  g.closePath();
  g.fillStyle = fill;
  g.fill();
}
/* Aether cosmic emblem (Byeolchae celestial family), centered around (x, y) at scale k. */
function prism(x, y, k, ink) {
  g.save(); g.translate(x, y + 2 * k); g.scale(k, k);
  // 1. Back half of tilted astronomical orbital ring
  g.save();
  g.rotate(-.46);
  g.beginPath(); g.ellipse(0, 1.5, 33, 10.8, 0, Math.PI * 1.04, Math.PI * 1.94);
  g.strokeStyle = ink; g.globalAlpha *= .28; g.lineWidth = Math.max(1.5, 1.75 / Math.max(.65, k)); g.stroke();
  g.restore();
  // 2. Constellation 'A' arch (echoes Byeolchae roof chevron + Aether apex)
  g.fillStyle = ink;
  g.fill(new Path2D('M0 -27 L25.5 23 L15.5 23 L0 -8.5 L-15.5 23 L-25.5 23 Z'));
  // 3. Front half of orbital ring sweeping gracefully across the lower legs
  g.save();
  g.rotate(-.46);
  g.beginPath(); g.ellipse(0, 1.5, 33, 10.8, 0, Math.PI * .06, Math.PI * .96);
  g.strokeStyle = C.clay; g.globalAlpha *= .68; g.lineWidth = Math.max(1.55, 1.8 / Math.max(.65, k)); g.stroke();
  // tiny satellite dot resting clearly at lower-left orbital aphelion
  const sx = Math.cos(3.16) * 33, sy = 1.5 + Math.sin(3.16) * 10.8;
  g.globalAlpha = 1;
  g.beginPath(); g.arc(sx, sy, 2.3, 0, Math.PI * 2); g.fillStyle = ink; g.fill();
  g.restore();
  // 4. Primary 4-point celestial star nestled inside the A arch
  star4(0, 10.2, 12.8, C.clay);
  // 5. Companion twin micro-star riding the upper-right orbital perihelion (Byeolchae signature)
  star4(24.2, -16.0, 6.2, C.clay);
  g.restore();
}
function chip(s, x, y, w, h, o = {}) {   // centred label in a hairline box
  rr(x, y, w, h, o.r ?? 6, o.fill, o.stroke, o.lw || 1.25, o.dash);
  T(s, x + w / 2, y + h / 2 + 1, { f: MONO, s: 13, w: 500, a: 'center', b: 'middle', c: C.cream, ...o.t });
}

/* ── paper & obsidian grounds (cached, static grain) ─────────────────────── */
function ground(c0, c1, grainRGB, grainA, mark) {
  const cv = document.createElement('canvas'); cv.width = W; cv.height = H;
  const x = cv.getContext('2d');
  const rg = x.createRadialGradient(W / 2, H * .46, 80, W / 2, H * .5, 1180);
  rg.addColorStop(0, c0); rg.addColorStop(1, c1); x.fillStyle = rg; x.fillRect(0, 0, W, H);
  const n = document.createElement('canvas'); n.width = W; n.height = H;
  const nx = n.getContext('2d'), im = nx.createImageData(W, H);
  let s = 20261222;                                   // seeded → identical grain every frame & run
  for (let i = 0; i < im.data.length; i += 4) {
    s = (s * 1664525 + 1013904223) >>> 0;
    im.data[i] = grainRGB[0]; im.data[i + 1] = grainRGB[1]; im.data[i + 2] = grainRGB[2]; im.data[i + 3] = ((s >>> 24) / 255) * grainA;
  }
  nx.putImageData(im, 0, 0); x.drawImage(n, 0, 0);
  // drafting registration: corner crosshairs + edge ticks, all outside the safe area
  x.strokeStyle = mark; x.lineWidth = 1;
  const seg = (a, b, c, d) => { x.beginPath(); x.moveTo(a + .5, b + .5); x.lineTo(c + .5, d + .5); x.stroke(); };
  for (const cx of [52, W - 52]) for (const cy of [40, H - 40]) { seg(cx - 9, cy, cx + 9, cy); seg(cx, cy - 9, cx, cy + 9); }
  for (let i = 1; i < 8; i++) { const tx = LM + i * 214; seg(tx, 36, tx, 44); seg(tx, H - 44, tx, H - 36); }
  for (let i = 1; i < 4; i++) { const ty = 80 + i * 230; seg(48, ty, 56, ty); seg(W - 56, ty, W - 48, ty); }
  return cv;
}
const BG_LIGHT = ground('#FAF8F3', '#ECE7DA', [92, 78, 54], 15, '#C7BDA9');
const BG_DARK = ground('#1C1B18', '#131210', [244, 241, 234], 9, '#3A3731');

/* ── masthead ────────────────────────────────────────────────────────────── */
function masthead(d, act, alpha) {
  A(alpha, () => {
    const ink = mix(C.ink, C.cream, d), meta = mix(C.meta, C.dmute, d), rail = mix(C.hair, C.dstroke, d);
    prism(LM + 17, 66, .6, ink);
    T('AETHER', LM + 48, 74, { w: 600, s: 17, ls: 3, c: ink });
    T('SWARM HARNESS · v0.1.0', LM + 160, 73, { f: MONO, s: 12, ls: .5, c: meta });
    const x0 = RM - (5 * 54 + 4 * 6);
    T(`0${act + 1} / 05`, x0 - 20, 73, { f: MONO, s: 13, w: 500, a: 'right', c: meta });
    for (let i = 0; i < 5; i++) {
      const x = x0 + i * 60, f = i < act ? 1 : i === act ? clamp((t - ACTS[i]) / (ACTS[i + 1] - ACTS[i])) : 0;
      rr(x, 66, 54, 4, 2, rail);
      if (f > 0) rr(x, 66, Math.max(4, 54 * f), 4, 2, i === act ? C.clay : mix(C.stone, C.dmute, d));
    }
  });
}
function kicker(s, x, y, p, c = C.clay) { A(p, () => { line(x, y - 5, x + 28 * p, y - 5, c, 2); T(s, x + 40, y, { f: MONO, s: 14, w: 500, ls: 2, c }); }); }

/* ── ACT 1 · thesis ──────────────────────────────────────────────────────── */
function terminal(x, y, w, h) {
  rr(x, y, w, h, 10, C.card, C.hair2, 1.25);
  line(x, y + 36, x + w, y + 36, C.hair); line(x, y + 64, x + w, y + 64, C.hair);
  for (let i = 0; i < 3; i++) { g.beginPath(); g.arc(x + 22 + i * 18, y + 18, 5, 0, 7); g.strokeStyle = C.hair2; g.lineWidth = 1.25; g.stroke(); }
  T('chat-cli — interactive session', x + w / 2, y + 23, { f: MONO, s: 12, c: C.meta, a: 'center' });
  let mxp = x + 20; ['File', 'Edit', 'View', 'Session', 'Model', 'Tools', 'Help'].forEach(m => { T(m, mxp, y + 55, { s: 13, c: C.stone }); mxp += TW(m, { s: 13 }) + 28; });
  // sidebar: chat history
  line(x + 190, y + 64, x + 190, y + h - 30, C.hair);
  T('CHAT HISTORY', x + 20, y + 92, { f: MONO, s: 11, ls: 1.5, c: C.meta });
  [130, 96, 142, 110, 84, 136, 102, 120].forEach((bw, i) => rr(x + 20, y + 108 + i * 27, bw, 9, 4.5, i === 1 ? C.stoneL : C.hair));
  // conversation + approval menu + prompt
  const mx = x + 214;
  rr(mx, y + 86, 300, 9, 4.5, C.hair); rr(mx, y + 104, 228, 9, 4.5, C.hair);
  rr(mx + 30, y + 132, 430, 108, 6, C.paper, C.hair2, 1);
  T('? Apply edit to src/main.rs', mx + 48, y + 160, { f: MONO, s: 13, w: 500, c: C.body });
  T('› 1. Yes', mx + 48, y + 184, { f: MONO, s: 13, c: C.ink });
  T('  2. Yes, and don’t ask again', mx + 48, y + 204, { f: MONO, s: 13, c: C.stone });
  T('  3. No, tell it what to do differently', mx + 48, y + 224, { f: MONO, s: 13, c: C.stone });
  rr(mx, y + 262, 360, 9, 4.5, C.hair);
  rr(mx, y + h - 82, w - 238, 38, 6, null, C.hair2, 1);
  T('>', mx + 14, y + h - 57, { f: MONO, s: 15, w: 600, c: C.body });
  if (Math.floor(t * 2.2) % 2 === 0) rr(mx + 32, y + h - 73, 9, 20, 1, C.body);
  line(x, y + h - 30, x + w, y + h - 30, C.hair);
  T('/help · ⏎ send · esc interrupt · shift+tab mode', x + 20, y + h - 11, { f: MONO, s: 11, c: C.meta });
  T('context 18k', x + w - 20, y + h - 11, { f: MONO, s: 11, c: C.meta, a: 'right' });
}
function act1() {
  kicker('01 · THESIS', LM, 160, P(.15, .6));
  const big = { f: SERIF, w: 500, a: 'center' };
  // A · humans at a terminal
  A(1 - L(3.83, .18), () => {
    rise(P(.3, .9), 262, 84, () => T('Most coding CLIs are built', 960, 262, { ...big, s: 84, ls: -2.5 }));
    rise(P(.5, .9), 356, 84, () => T('for humans at a terminal.', 960, 356, { ...big, s: 84, ls: -2.5 }));
  });
  const tx = 580, ty = 436, tw = 760, th = 376, gone = 1 - L(5.12, .26);
  A(P(.9, .8) * gone * (1 - .62 * L(4.01, .3)), () => terminal(tx, ty, tw, th));
  A(P(1.5, .6) * gone, () => T('1 HUMAN · INTERACTIVE CHAT CLI', 960, ty + th + 44, { f: MONO, s: 14, w: 500, ls: 2.5, c: mix(C.meta, C.stoneL, L(4.01, .3)), a: 'center' }));
  A(gone, () => line(tx - 28, ty + th + 14, tx + tw + 28, ty - 14, C.clay, 2, P(4.01, .5)));
  // B · "Aether is not."
  A(gone, () => rise(P(4.01, .55), 320, 148, () => R([['Aether is ', {}], ['not.', { i: true, w: 400, c: C.clay }]], 960, 320, { ...big, s: 148, ls: -3 })));
  // C · pure Rust harness for swarms
  rise(P(5.38, .8), 262, 76, () => T('A pure Rust execution harness,', 960, 262, { ...big, s: 76, ls: -2.2 }));
  rise(P(5.55, .8), 350, 76, () => R([['engineered for ', {}], ['agent swarms', { i: true, w: 400, c: C.clay }], ['.', {}]], 960, 350, { ...big, s: 76, ls: -2.2 }));
  const cy = 664;
  // orchestrator
  A(P(5.75, .6), () => {
    rr(LM, cy - 52, 292, 104, 8, C.card, C.hair2, 1.25);
    T('SWARM ORCHESTRATOR', LM + 146, cy - 4, { w: 600, s: 15, ls: 2, a: 'center' });
    T('plan · dispatch · verify', LM + 146, cy + 22, { f: MONO, s: 13, c: C.meta, a: 'center' });
  });
  arrow([[LM + 292, cy], [506, cy]], P(6.15, .5), C.hair2, 1.5);
  // Aether harness
  A(P(6.45, .6), () => {
    rr(516, cy - 80, 372, 160, 10, C.card, C.clay, 2);
    prism(566, cy - 18, 1.05, C.ink);
    T('AETHER', 612, cy - 14, { w: 700, s: 30, ls: 4 });
    T('RUST HARNESS', 613, cy + 14, { w: 600, s: 14, ls: 3, c: C.clayD });
    line(540, cy + 34, 864, cy + 34, C.hair);
    T('1 tool · exec · 3.94 MB idle', 540, cy + 60, { f: MONO, s: 13, c: C.meta });
  });
  // conduits → 4×4 worker lattice
  const gx = 1040, gy = cy - 196, nw = 176, nh = 86, gap = 16, bus = 968;
  const pc = P(6.85, .65);
  line(888, cy, bus, cy, C.clay, 1.5, pc);
  const tags = ['exec', 'sandbox', 'ledger'];
  for (let r = 0; r < 4; r++) {
    const ry = gy + r * (nh + gap) + nh / 2, pr = P(7.20 + r * .08, .55);
    if (pr > 0) { line(bus, cy, bus, lerp(cy, ry, pr), C.clay, 1.5); arrow([[bus, ry], [gx - 8, ry]], pr, C.clay, 1.5); }
    for (let c = 0; c < 4; c++) {
      const i = r * 4 + c, x = gx + c * (nw + gap), y = gy + r * (nh + gap), p = P(7.35 + i * .055, .52);
      if (c) line(x - gap, ry, x, ry, C.hair2, 1, p);
      A(p, () => {
        g.translate(0, (1 - p) * 10);
        const warm = i % 5 === 2, col = warm ? C.clay : C.sage, pulse = .5 + .5 * Math.sin(t * 2.6 + i * .9);
        rr(x, y, nw, nh, 7, C.card, C.hair2, 1.25);
        A(.16 + .2 * pulse, () => dot(x + 24, y + 28, 9, col)); dot(x + 24, y + 28, 4.5, col);
        T('W' + String(i + 1).padStart(2, '0'), x + 44, y + 34, { f: MONO, s: 15, w: 600 });
        T(tags[i % 3], x + 18, y + 66, { f: MONO, s: 13, c: C.meta });
        check(x + nw - 26, y + 61, 12, col, 1.75, P(7.72 + i * .055, .38));
      });
    }
  }
  A(P(8.45, .6), () => T('16 AUTONOMOUS WORKERS · ONE HARNESS · ZERO HUMANS IN THE LOOP', gx, gy + 4 * (nh + gap) + 22, { f: MONO, s: 13, ls: 1.5, c: C.meta }));
}

/* ── ACT 2 · why human CLIs break at swarm scale ─────────────────────────── */
function act2() {
  kicker('02 · THE SWARM SCALING BOTTLENECK', LM, 160, P(10.02, .6));
  rise(P(10.12, .8), 232, 60, () => T('What happens when you spawn 16 parallel workers?', LM, 232, { f: SERIF, s: 60, w: 500, ls: -1.6 }));
  const top = 300, bot = 928;
  line(960, top, 960, lerp(top, bot, P(10.3, .9)), C.hair);
  // left — human-facing CLI
  const lx = LM, lw = 796;
  A(P(10.3, .6), () => {
    T('HUMAN-FACING CLI', lx, top + 30, { w: 600, s: 14, ls: 2.5, c: C.stone });
    T('Codex CLI · Claude Code', lx + lw, top + 30, { f: MONO, s: 13, c: C.meta, a: 'right' });
    line(lx, top + 48, lx + lw * P(10.3, .8), top + 48, C.hair2);
    T('TURN-0 CONTEXT WALL', lx, top + 88, { f: MONO, s: 12, ls: 1.5, c: C.meta });
  });
  const layers = ['system prompts', 'tool schemas', 'interactive menus', 'chat history'];
  layers.forEach((name, i) => {              // builds bottom-up
    const p = P(10.6 + i * .70, .6), y = top + 332 - i * 50;
    A(p, () => {
      g.translate(0, -(1 - p) * 18);
      rr(lx, y, lw, 44, 4, mix('#E2DCCF', '#BDB6A8', i / 3), mix('#CFC7B6', '#A69F92', i / 3), 1);
      T(name, lx + 18, y + 28, { f: MONO, s: 14, w: 500, c: C.ink });
      T(`layer ${i + 1} / 4`, lx + lw - 18, y + 28, { f: MONO, s: 12, c: C.body, a: 'right' });
    });
  });
  rise(P(12.8, .7), top + 148, 46, () => {
    const w = TW('17,952–20,427 tok', { f: MONO, s: 46, w: 600, ls: -1 });
    T('17,952–20,427 tok', lx, top + 148, { f: MONO, s: 46, w: 600, ls: -1 });
    T('just to reply “OK”', lx + w + 22, top + 148, { s: 18, c: C.body });
  });
  A(P(13.85, .5), () => T('SWARM MEMORY PRESSURE', lx, top + 436, { f: MONO, s: 12, ls: 1.5, c: C.meta }));
  rise(P(14.05, .7), top + 492, 40, () => T('437 MB × 16 ≈ 7.0 GB RAM', lx, top + 492, { f: MONO, s: 40, w: 600, ls: -1 }));
  const sw = (lw - 15 * 5) / 16;
  for (let i = 0; i < 16; i++) {
    const x = lx + i * (sw + 5), p = P(14.35 + i * .13, .35);
    A(P(13.95, .5), () => rr(x, top + 520, sw, 30, 3, null, C.hair2, 1));
    A(p, () => rr(x, top + 520, sw, 30, 3, mix('#C9A77C', '#A5432B', i / 15)));
  }
  A(P(16.05, .6), () => T('16 workers spawned — before writing a single line of code', lx, top + 588, { s: 16, c: C.body }));
  // right — Aether swarm harness
  const cx = 1020, cw = 796, on = P(16.77, .6), px = cx + 40;
  A(.45 + .55 * on, () => {
    rr(cx, top, cw, bot - top, 8, on > 0 ? `rgba(250,248,243,${on})` : null, C.hair, 1.25);
    if (on > 0) rr(cx, top, cw * on, 3, 1.5, C.clay);
    prism(px + 11, top + 40, .44, mix(C.stone, C.ink, on));
    T('AETHER SWARM HARNESS', px + 34, top + 46, { w: 600, s: 14, ls: 2.5, c: mix(C.stone, C.ink, on) });
    T('pure Rust · 1-tool exec', cx + cw - 40, top + 46, { f: MONO, s: 13, c: C.meta, a: 'right' });
  });
  const specs = [
    [17.76, '2.3 ms', 'Cold start (p50)', 'process boot to ready'],
    [19.60, '3.94 MB', 'Idle RSS', 'Python tasks peak at 21.5 MB · 19.7× lower'],
    [21.39, '202 tok', 'Turn-0 “OK”', '88.9× smaller than Codex'],
  ];
  specs.forEach(([beat, val, title, sub], i) => {
    const y = top + 72 + i * 116, p = P(beat, .55);
    A(on, () => line(px, y, cx + cw - 40, y, C.hair));
    if (p <= 0) return;
    rise(p, y + 80, 60, () => T(val, px, y + 80, { f: MONO, s: 60, w: 600, ls: -2 }));
    A(P(beat + .12, .5), () => {
      line(px + 300, y + 30, px + 300, y + 30 + 58 * p, C.clay, 2);
      T(title, px + 322, y + 54, { w: 600, s: 21 });
      T(sub, px + 322, y + 82, { s: 15, c: C.meta });
    });
  });
  A(on, () => line(px, top + 420, cx + cw - 40, top + 420, C.hair));
  const lit = P(21.90, .4), step = (cw - 80 - 78) / 7;
  for (let i = 0; i < 16; i++) {
    const x = px + (i % 8) * step, y = top + 452 + Math.floor(i / 8) * 52;
    A(on, () => {
      rr(x, y, 78, 40, 5, lit > 0 ? `rgba(74,124,89,${.1 * lit})` : null, mix(C.hair2, C.sage, lit), 1.25);
      dot(x + 17, y + 20, 4, mix(C.hair2, C.sage, lit));
      T('w' + String(i + 1).padStart(2, '0'), x + 30, y + 25, { f: MONO, s: 13, w: 500, c: mix(C.stoneL, C.ink, lit) });
    });
  }
  A(P(22.05, .5), () => T('16 parallel workers · ~63 MB idle · 1-tool exec', px, top + 590, { f: MONO, s: 16, w: 500, c: C.ink }));
}

/* ── ACT 3 · pure swarm primitives (obsidian) ────────────────────────────── */
const BEATS3 = [26.77, 29.12, 32.06, 35.93];
function card3(i, title, tag, accent, draw) {
  const x = LM + (i % 2) * 868, y = 304 + Math.floor(i / 2) * 348, w = 844, h = 324, beat = BEATS3[i];
  const on = L(beat, .4), hot = on * (1 - .7 * L(BEATS3[i + 1] ?? 99, .6)), intro = P(24.2 + i * .14, .7);
  A(intro * lerp(.42, 1, on), () => {
    g.translate(0, (1 - intro) * 16);
    rr(x, y, w, h, 10, C.dcard, mix(C.dstroke, accent, hot), 1.5);
    T('0' + (i + 1), x + 32, y + 48, { f: MONO, s: 15, w: 500, c: accent });
    T(title, x + 70, y + 49, { w: 600, s: 22, c: C.cream });
    const twd = TW(tag, { f: MONO, s: 13 }) + 28;
    chip(tag, x + w - 32 - twd, y + 26, twd, 32, { r: 16, stroke: C.dstroke, t: { c: C.dmute, w: 400 } });
    line(x + 32, y + 76, x + w - 32, y + 76, C.dhair);
    if (on > 0) draw(x, y + 76, beat);
  });
}
function act3() {
  kicker('03 · UNIVERSAL SWARM SUBSTRATE', LM, 160, P(23.68, .6));
  rise(P(23.82, .8), 232, 64, () => R([['Zero domain logic. ', {}], ['Pure swarm primitives.', { i: true, w: 400, c: C.clay }]], LM, 232, { f: SERIF, s: 64, w: 500, ls: -1.8, c: C.cream }));
  A(P(25.15, .7), () => T('No git heuristics · No cargo special-cases · 10-crate Rust workspace', LM, 272, { f: MONO, s: 15, c: C.dmute }));
  const mono = (s, x, y, c = C.dmute, o = {}) => T(s, x, y, { f: MONO, s: 12, c, ...o });

  card3(0, 'Isolated Ledgers & Detached Jobs', 'note · bg', C.clay, (x, y, b) => {
    for (let k = 0; k < 3; k++) {
      const ly = y + 52 + k * 58, s = b + .2 + k * .3, p = P(s, .5), done = L(s + 1.5 + k * .35, .3);
      A(p, () => {
        g.beginPath(); g.arc(x + 56, ly, 20, 0, 7); g.strokeStyle = C.clay; g.lineWidth = 1.5; g.stroke();
        T('W' + (k + 1), x + 56, ly + 1, { f: MONO, s: 13, w: 600, c: C.cream, a: 'center', b: 'middle' });
      });
      arrow([[x + 76, ly], [x + 136, ly]], P(s + .15, .4), C.dmute, 1.25);
      A(P(s + .3, .4), () => chip(`w${k + 1}/ledger.json`, x + 144, ly - 19, 176, 38, { fill: '#232220', stroke: '#45413A' }));
      arrow([[x + 320, ly], [x + 392, ly]], P(s + .5, .4), C.dmute, 1.25, [4, 4]);
      A(P(s + .7, .4), () => {
        const col = mix(C.clay, C.sageL, done);
        rr(x + 400, ly - 19, 236, 38, 6, '#232220', col, 1.25);
        T(`bg job-${k + 1}`, x + 416, ly + 1, { f: MONO, s: 13, w: 500, c: C.cream, b: 'middle' });
        T(done > .5 ? 'done' : 'running', x + 596, ly + 1, { f: MONO, s: 13, c: col, a: 'right', b: 'middle' });
        if (done > .5) check(x + 614, ly, 11, C.sageL, 1.75, done);
        else { g.beginPath(); g.arc(x + 614, ly, 6, t * 5, t * 5 + 4.2); g.strokeStyle = C.clay; g.lineWidth = 1.75; g.stroke(); }
      });
      A(P(s + .9, .4), () => { line(x + 652, ly, x + 676, ly, C.dstroke); mono('isolated', x + 688, ly + 4, C.dmute, { s: 13 }); });
    }
    A(P(b + 1.6, .5), () => mono('one ledger per run · zero shared-state lock contention', x + 32, y + 226));
  });

  card3(1, 'Kernel OS Seatbelt Sandboxes', 'read-only · workspace-write', C.sageL, (x, y, b) => {
    A(P(b + .15, .6), () => {
      rr(x + 32, y + 22, 508, 200, 8, 'rgba(118,176,136,.05)', C.sageL, 1.5, [7, 6]);
      mono('KERNEL SEATBELT PERIMETER', x + 52, y + 50, C.sageL, { ls: 1.5 });
    });
    A(P(b + .5, .5), () => {
      rr(x + 60, y + 86, 150, 70, 6, '#232220', '#45413A', 1.25);
      T('exec', x + 135, y + 118, { f: MONO, s: 18, w: 600, c: C.cream, a: 'center' }); mono('the only tool', x + 135, y + 140, C.dmute, { a: 'center' });
      rr(x + 310, y + 86, 200, 70, 6, '#232220', '#45413A', 1.25);
      T('workspace/', x + 410, y + 118, { f: MONO, s: 16, w: 500, c: C.cream, a: 'center' }); mono('read · write', x + 410, y + 140, C.sageL, { a: 'center' });
    });
    arrow([[x + 210, y + 121], [x + 300, y + 121]], P(b + .8, .4), C.sageL, 1.5);
    A(P(b + 1.3, .5), () => mono('enforced by the OS kernel, not by a prompt', x + 60, y + 196));
    A(P(b + 1.0, .5), () => {
      rr(x + 640, y + 78, 172, 86, 6, '#232220', '#45413A', 1.25);
      rr(x + 660, y + 110, 20, 16, 3, null, C.cream, 1.5);                                   // padlock
      g.beginPath(); g.arc(x + 670, y + 110, 6, Math.PI, 0); g.strokeStyle = C.cream; g.lineWidth = 1.5; g.stroke();
      T('credentials', x + 692, y + 124, { f: MONO, s: 14, w: 500, c: C.cream }); mono('~/.ssh · keychain', x + 660, y + 148);
    });
    const pd = P(b + 1.5, .5);
    if (pd > 0) {
      line(x + 510, y + 121, lerp(x + 510, x + 572, pd), y + 121, C.clay, 1.5);
      A(pd, () => { line(x + 608, y + 121, x + 640, y + 121, C.dstroke, 1.25, 1, [3, 4]); cross(x + 590, y + 121, 6, C.clay, 2); mono('denied', x + 590, y + 148, C.clay, { a: 'center' }); });
    }
    A(P(b + 1.9, .5), () => {
      g.beginPath(); g.moveTo(x + 652, y + 186); g.lineTo(x + 664, y + 191); g.lineTo(x + 664, y + 202); g.quadraticCurveTo(x + 663, y + 212, x + 652, y + 217);
      g.quadraticCurveTo(x + 641, y + 212, x + 640, y + 202); g.lineTo(x + 640, y + 191); g.closePath(); g.strokeStyle = C.sageL; g.lineWidth = 1.5; g.stroke();
      check(x + 652, y + 201, 10, C.sageL, 1.75);
      mono('walled outside', x + 676, y + 198, C.sageL); mono('the perimeter', x + 676, y + 214, C.sageL);
    });
  });

  card3(2, 'Deterministic Exit Gates', '--done-check · --resume', C.sageL, (x, y, b) => {
    const by = y + 44, mid = by + 30, pass = L(b + 2.9, .3);
    const box = (bx, w, a, s2, stroke, p, c = C.cream) => A(p, () => {
      rr(bx, by, w, 60, 6, '#232220', stroke, 1.25);
      T(a, bx + w / 2, by + 26, { w: 600, s: 15, c, a: 'center' }); mono(s2, bx + w / 2, by + 46, C.dmute, { a: 'center' });
    });
    box(x + 32, 176, 'Worker exit', 'claims “done”', '#45413A', P(b + .1, .4));
    arrow([[x + 208, mid], [x + 292, mid]], P(b + .4, .4), C.dmute, 1.25);
    box(x + 300, 220, 'Supervisor check', '--done-check', '#45413A', P(b + .5, .4));
    const loop = [[x + 410, by + 60], [x + 410, y + 170], [x + 120, y + 170], [x + 120, by + 68]];
    arrow(loop, P(b + .9, .9), C.clay, 1.5);
    A(P(b + 1.2, .4), () => {
      T('FAIL · exit 1', x + 265, y + 158, { f: MONO, s: 13, w: 600, c: C.clay, a: 'center' });
      mono('--resume · persistent session', x + 265, y + 192, C.dmute, { a: 'center' });
    });
    arrow([[x + 520, mid], [x + 618, mid]], P(b + 2.4, .5), C.sageL, 1.5);
    A(.4 + .6 * pass, () => {
      rr(x + 626, by, 186, 60, 6, pass > 0 ? 'rgba(118,176,136,.12)' : '#232220', mix('#45413A', C.sageL, pass), 1.5);
      T('EXIT 0', x + 706, mid + 1, { f: MONO, s: 17, w: 600, c: mix(C.dmute, C.sageL, pass), a: 'center', b: 'middle' });
      if (pass > 0) check(x + 766, mid, 13, C.sageL, 2, pass);
    });
    A(P(b + 3.0, .5), () => { mono('workers cannot', x + 812, y + 176, C.dmute, { a: 'right' }); mono('bluff “done”', x + 812, y + 194, C.cream, { a: 'right' }); });
    // travelling work token: worker → check → FAIL loop → worker → check → EXIT 0
    const u = t - b, at = (pts, p) => { g.save(); g.globalAlpha = 0; const e = poly(pts, p, '#000', 0.01); g.restore(); return e.tip; };
    let pos = null, col = C.cream;
    if (u > .4 && u < .9) pos = at([[x + 208, mid], [x + 300, mid]], (u - .4) / .5);
    else if (u >= .9 && u < 1.9) { pos = at(loop, eio(u - .9)); col = C.clay; }
    else if (u >= 1.9 && u < 2.4) pos = at([[x + 208, mid], [x + 300, mid]], (u - 1.9) / .5);
    else if (u >= 2.4 && u < 2.9) { pos = at([[x + 520, mid], [x + 626, mid]], (u - 2.4) / .5); col = C.sageL; }
    if (pos) dot(pos[0], pos[1], 5, col);
  });

  card3(3, 'Mid-Stream Retry & Pool Quarantine', 'retry-after · 401/403 pool', C.clay, (x, y, b) => {
    const ya = y + 50, yb = y + 108, yc = y + 166;
    const ticks = (x0, n, ly, p, c, a = 1) => { for (let i = 0; i < n; i++) if (i < n * p) A(a, () => rr(x0 + i * 14, ly - 8, 6, 16, 1.5, c)); };
    // account A — stream dies mid-response
    A(P(b + .1, .4), () => chip('acct A', x + 32, ya - 18, 98, 36, { fill: '#232220', stroke: '#45413A' }));
    const dropped = L(b + 1.2, .4);
    ticks(x + 150, 20, ya, L(b + .3, .7), C.cream, 1 - .7 * dropped);
    A(dropped, () => line(x + 146, ya, x + 428, ya, C.clay, 1.25));
    A(P(b + 1.0, .3), () => chip('503', x + 440, ya - 18, 66, 36, { fill: 'rgba(217,119,87,.14)', stroke: C.clay, t: { c: C.clay, w: 600 } }));
    A(P(b + 1.3, .4), () => mono('mid-stream · uncommitted turn dropped', x + 524, ya + 4));
    // account B — quarantined
    A(P(b + .2, .4) * .7, () => chip('acct B', x + 32, yb - 18, 98, 36, { fill: '#232220', stroke: '#45413A', t: { c: C.dmute } }));
    A(P(b + 1.5, .4), () => chip('403 · quarantined', x + 150, yb - 18, 178, 36, { stroke: C.clayD, dash: [5, 4], t: { c: C.clay } }));
    // retry-after hop skips B, lands on C
    arrow([[x + 473, ya + 18], [x + 473, yc - 16]], P(b + 1.6, .45), C.clay, 1.5);
    A(P(b + 1.75, .4), () => mono('retry-after · skips quarantined slot', x + 492, yb + 4, C.clay));
    // account C — healthy, stream completes
    A(P(b + .3, .4), () => chip('acct C', x + 32, yc - 18, 98, 36, { fill: '#232220', stroke: C.sageL }));
    ticks(x + 150, 34, yc, L(b + 1.95, .7), C.sageL);
    A(L(b + 2.65, .25), () => { check(x + 648, yc, 13, C.sageL, 2, L(b + 2.65, .3)); T('stream complete', x + 668, yc + 5, { f: MONO, s: 13, w: 500, c: C.sageL }); });
    A(P(b + 2.8, .5), () => mono('multi-account pool · 401/403 slots cool down, healthy slots carry on', x + 32, y + 226));
  });
}

/* ── ACT 4 · measured Polyglot benchmarks ────────────────────────────────── */
const BENCH = [{
  t0: 40.38, kick: '04 · MEASURED BENCHMARKS · 1/2', head: 'Aether vs Codex CLI', base: 'Codex CLI', badge: '12/12 vs 12/12 (100%)',
  sub: 'gpt-6.3-astra · 12-task Aider Polyglot (Rust, Go, Python) · interleaved AB/BA · fixed medium · personal MCPs off',
  cols: [
    { beat: 46.62, label: 'INPUT TOKENS', big: '12.35×', word: 'fewer', a: '1,216,586', b: '98,508', r: 98508 / 1216586, foot: '−91.9% · 3.12× fewer uncached' },
    { beat: 48.80, label: 'WALL TIME', big: '1.32×', word: 'faster', a: '347.8s', b: '263.0s', r: 263.0 / 347.8, foot: '12/12 task sweep' },
    { beat: 50.36, label: 'AVG PEAK RAM', big: '4.29×', word: 'lower', a: '437.4 MB', b: '102.0 MB', r: 102.0 / 437.4, foot: '19.7× on Python · 21.5 MB' },
  ],
  note: [['3-Model Combined (72 runs · Terra / Sol / Astra):', { w: 600, c: C.ink }], ['  36/36* pass · 11.41× fewer input tokens (430k vs 4.91M) · 6.08× lower RAM · 1.57× faster', {}]],
  fine: '* Sol: 34/36 initial + 2 untouched re-grades — see bench/results',
}, {
  t0: 52.43, kick: '04 · MEASURED BENCHMARKS · 2/2', head: 'Aether vs Claude Code', base: 'Stock Claude Code', badge: '12/12 × 3 (100%)',
  sub: 'claude-sonnet-5-5 · 36 controlled runs (12-task Polyglot) · Stock vs wrap-claude vs Native Rust',
  cols: [
    { beat: 55.51, label: 'INPUT TOKENS (wrap-claude)', big: '7.10×', word: 'fewer', a: '907,583', b: '127,911', r: 127911 / 907583, foot: '−85.9% · Turn-0 1,407 vs 20,427' },
    { beat: 57.17, label: 'WALL TIME (wrap-claude)', big: '1.17×', word: 'faster', a: '173.0s', b: '148.2s', r: 148.2 / 173.0, foot: '10/12 task wins' },
    { beat: 58.33, label: 'EST. API-EQUIV COST', big: '−55.6%', word: '2.25× lower', a: '$0.99', b: '$0.44', r: 0.44 / 0.99, foot: 'list-rate est. · CLI $0.35 vs $0.78' },
  ],
  note: [['Native Rust aether run (BYOK, 12/12):', { w: 600, c: C.ink }], ['  6.15× fewer input tokens (147.6k) · 1.94× lower avg RAM (81.7 vs 158.5 MB · 7.2× on Python)', {}]],
}];
function bench(d) {
  const s = d.t0;
  kicker(d.kick, LM, 160, P(s, .6));
  rise(P(s + .1, .8), 230, 58, () => T(d.head, LM, 230, { f: SERIF, s: 58, w: 500, ls: -1.6 }));
  A(P(s + .5, .7), () => T(d.sub, LM, 272, { f: MONO, s: 15, c: C.meta }));
  A(P(s + .8, .6), () => {
    const o = { f: MONO, s: 17, w: 600 }, w = TW(d.badge, o) + 74;
    rr(RM - w, 194, w, 46, 23, 'rgba(74,124,89,.09)', C.sage, 1.5);
    check(RM - w + 30, 217, 13, C.sage, 2.25, P(s + 1.0, .5));
    T(d.badge, RM - 26, 218, { ...o, c: C.sage, a: 'right', b: 'middle' });
  });
  const cw = 552, top = 312, ch = 468;
  d.cols.forEach((c, i) => {
    const x = LM + i * 580, intro = P(s + 1.0 + i * .14, .7), hit = P(c.beat, .7), ix = x + 36, iw = cw - 72;
    A(intro, () => {
      g.translate(0, (1 - intro) * 18);
      rr(x, top, cw, ch, 8, C.card, C.hair, 1.25);
      rr(x, top, cw * lerp(.12, 1, hit), 3, 1.5, hit > 0 ? C.clay : C.hair2);
      T(c.label, ix, top + 54, { f: MONO, s: 13, w: 500, ls: 1.5, c: C.meta });
      rise(hit, top + 176, 112, () => {
        const o = { f: SERIF, s: 112, w: 500, ls: -3 }, w = TW(c.big, o);
        T(c.big, ix, top + 176, o);
        const parts = c.word.split(' '), wo = { f: SERIF, s: 40, i: true, c: C.clay };
        if (parts.length > 1) { T(parts[0], ix + w + 16, top + 132, wo); T(parts[1], ix + w + 16, top + 176, wo); }
        else T(c.word, ix + w + 16, top + 176, wo);
      });
      line(ix, top + 214, ix + iw, top + 214, C.hair);
      // baseline bar grows with the card, Aether bar lands on the spoken beat
      const pa = P(s + 1.4 + i * .14, .9);
      T(d.base, ix, top + 260, { w: 500, s: 15, c: C.body });
      A(pa, () => T(c.a, ix + iw, top + 260, { f: MONO, s: 17, w: 500, c: C.body, a: 'right' }));
      rr(ix, top + 274, iw, 12, 6, C.edge); if (pa > 0) rr(ix, top + 274, Math.max(12, iw * pa), 12, 6, C.bar);
      T('Aether', ix, top + 336, { w: 600, s: 15, c: C.ink });
      A(hit, () => T(c.b, ix + iw, top + 336, { f: MONO, s: 17, w: 600, c: C.clayD, a: 'right' }));
      rr(ix, top + 350, iw, 12, 6, C.edge); if (hit > 0) rr(ix, top + 350, Math.max(12, iw * c.r * hit), 12, 6, C.clay);
      line(ix, top + 398, ix + iw, top + 398, C.hair);
      A(P(c.beat + .25, .6), () => T(c.foot, ix, top + 434, { f: MONO, s: 14, c: C.meta }));
    });
  });
  A(P(s + 2.2, .8), () => {
    line(LM, 836, LM + (RM - LM) * P(s + 2.2, 1), 836, C.hair2);
    R(d.note, LM, 874, { f: MONO, s: 15, c: C.body });
    if (d.fine) T(d.fine, LM, 902, { f: MONO, s: 12, c: C.meta });
  });
}
function act4() {
  const out = eio(L(52.22, .21)), inn = P(52.43, .5);
  A(1 - out, () => { g.translate(-48 * out, 0); bench(BENCH[0]); });
  A(L(52.43, .21), () => { g.translate(48 * (1 - inn), 0); bench(BENCH[1]); });
}

/* ── ACT 5 · finale & poster ─────────────────────────────────────────────── */
function act5() {
  const wo = { w: 700, s: 116, ls: 14 }, ww = TW('AETHER', wo), mk = 2.2, mw = 58 * mk, gapx = 40, x0 = 960 - (mw + gapx + ww) / 2;
  const pm = spring(L(61.45, .9));
  A(L(61.45, .3), () => prism(x0 + mw / 2, 273 + (1 - pm) * 14, mk * lerp(.9, 1, pm), C.ink));
  rise(P(61.60, .8), 328, 116, () => T('AETHER', x0 + mw + gapx, 328, wo));
  rise(P(62.35, .8), 462, 56, () => R([['Built for ', {}], ['agent swarms', { i: true, c: C.clay }], [', not humans.', {}]], 960, 462, { f: SERIF, s: 56, w: 400, ls: -1.2, a: 'center' }));
  const cells = [['202 tok', 'TURN-0 (ASTRA)'], ['2.3 ms', 'COLD START'], ['3.94 MB', 'IDLE RSS'], ['12.35× / 7.10×', 'FEWER TOKENS']];
  cells.forEach(([v, l], i) => {
    const cx = 360 + i * 400, p = P(63.15 + i * .12, .6);
    if (i) line(cx - 200, 572, cx - 200, 572 + 112 * p, C.hair2);
    rise(p, 624, 40, () => T(v, cx, 624, { f: MONO, s: 40, w: 600, ls: -1, a: 'center' }));
    A(p, () => T(l, cx, 668, { w: 500, s: 13, ls: 2.5, c: C.meta, a: 'center' }));
  });
  A(P(63.80, .6), () => {
    const a = 'github.com/207studio-founder/aether', b = 'MIT · macOS / Linux / Windows', ao = { f: MONO, s: 21, w: 600 }, bo = { w: 500, s: 16, c: C.body };
    const wa = TW(a, ao), wb = TW(b, bo), w = wa + wb + 36 * 2 + 49, x = 960 - w / 2, y = 762;
    rr(x, y, w, 62, 31, C.card, C.hair2, 1.25);
    T(a, x + 36, y + 32, { ...ao, b: 'middle' });
    line(x + 36 + wa + 24, y + 20, x + 36 + wa + 24, y + 42, C.hair2);
    T(b, x + 36 + wa + 49, y + 32, { ...bo, b: 'middle' });
  });
  A(P(64.05, .5), () => T('Directed & visually audited by Claude Mythos 5.2 on Aether · Voice & SFX via ElevenLabs · All raw JSON logs in repo', 960, 1004, { f: MONO, s: 13, c: C.meta, a: 'center' }));
}

/* ── frame composition ───────────────────────────────────────────────────── */
const ACT_FN = [act1, act2, act3, act4, act5];
function actAlpha(i) {             // 0.42 s cut: 0.21 s out to bare ground, 0.21 s in
  const a = ACTS[i], b = ACTS[i + 1];
  return (i ? clamp((t - a) / .21) : clamp(t / .3)) * (i < 4 ? 1 - clamp((t - (b - .21)) / .21) : 1);
}
function renderFrame(frame) {
  t = frame / FPS;
  const dark = eio((t - (ACTS[2] - .225)) / .45) - eio((t - (ACTS[3] - .225)) / .45);   // 0.45 s light↔dark crossfades
  g.setTransform(1, 0, 0, 1, 0, 0); g.globalAlpha = 1;
  g.drawImage(BG_LIGHT, 0, 0);
  if (dark > 0) A(dark, () => g.drawImage(BG_DARK, 0, 0));
  let act = 0; while (act < 4 && t >= ACTS[act + 1]) act++;
  masthead(dark, act, 1 - L(ACTS[4] - .21, .21));
  for (let i = 0; i < 5; i++) { const a = actAlpha(i); if (a > 0) A(a, ACT_FN[i]); }
}

const FACES = [`500 40px ${SERIF}`, `400 40px ${SERIF}`, `600 40px ${SERIF}`, `italic 400 40px ${SERIF}`, `italic 500 40px ${SERIF}`,
  ...[400, 500, 600, 700].map(w => `${w} 20px ${SANS}`), ...[400, 500, 600].map(w => `${w} 20px ${MONO}`)];
const ready = Promise.all(FACES.map(f => document.fonts.load(f, 'Aether×−≈·“”—0123').catch(() => null))).then(() => document.fonts.ready);
window.AETHER_MOTION = {
  width: W, height: H, fps: FPS, durationSec: DUR, posterFrame: 1965,
  keyframes: [2.5, 4.7, 8.6, 15.2, 22.3, 31.2, 39.0, 51.2, 60.0, 65.5],
  ready, renderFrame,
};
ready.then(() => renderFrame(1965));
})();

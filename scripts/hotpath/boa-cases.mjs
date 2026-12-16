// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

const numericSource = `
(function () {
  const W = 12, H = 12, ROW = W + 2, SIZE = ROW * (H + 2);
  const u = new Array(SIZE), v = new Array(SIZE), u0 = new Array(SIZE), v0 = new Array(SIZE);
  const dens = new Array(SIZE), dens0 = new Array(SIZE);
  for (let i = 0; i < SIZE; i++) {
    u[i] = 0; v[i] = 0; u0[i] = 0; v0[i] = 0; dens[i] = 0; dens0[i] = 0;
  }
  for (let i = 1; i <= 10; i++) {
    dens[i * ROW + i] = 5; u[i * ROW + i] = i * 0.5; v[i * ROW + i] = -i * 0.25;
    dens[i * ROW + (12 - i)] = 12; u[i * ROW + (12 - i)] = -i * 0.5;
    v[i * ROW + (12 - i)] = i * 0.75;
  }
  function setBnd(b, x) {
    for (let i = 1; i <= W; i++) {
      x[i] = b === 1 ? -x[i + ROW] : x[i + ROW];
      x[i + (H + 1) * ROW] = b === 1 ? -x[i + H * ROW] : x[i + H * ROW];
    }
    for (let j = 1; j <= H; j++) {
      x[j * ROW] = b === 2 ? -x[1 + j * ROW] : x[1 + j * ROW];
      x[W + 1 + j * ROW] = b === 2 ? -x[W + j * ROW] : x[W + j * ROW];
    }
  }
  function linSolve(b, x, x0, a, c, iters) {
    const cRecip = 1 / c;
    for (let k = 0; k < iters; k++) {
      for (let j = 1; j < H; j++) {
        for (let i = 1; i < W; i++) {
          const idx = i + j * ROW;
          x[idx] = (x0[idx] + a * (x[idx - 1] + x[idx + 1] + x[idx - ROW] + x[idx + ROW])) * cRecip;
        }
      }
      setBnd(b, x);
    }
  }
  function advect(b, d, d0, uu, vv, dt) {
    const dtx = dt * (W - 2), dty = dt * (H - 2);
    for (let j = 1; j < H; j++) {
      for (let i = 1; i < W; i++) {
        const idx = i + j * ROW;
        let x = i - dtx * uu[idx];
        let y = j - dty * vv[idx];
        if (x < 0.5) x = 0.5;
        if (x > W + 0.5) x = W + 0.5;
        if (y < 0.5) y = 0.5;
        if (y > H + 0.5) y = H + 0.5;
        const i0 = x | 0, j0 = y | 0;
        const i1 = i0 + 1, j1 = j0 + 1;
        const s1 = x - i0, s0 = 1 - s1, t1 = y - j0, t0 = 1 - t1;
        const a = i0 + j0 * ROW, bb = i0 + j1 * ROW;
        const c = i1 + j0 * ROW, dd = i1 + j1 * ROW;
        d[idx] = s0 * (t0 * d0[a] + t1 * d0[bb]) + s1 * (t0 * d0[c] + t1 * d0[dd]);
      }
      setBnd(b, d);
    }
  }
  function project(uu, vv, p, div) {
    const h = 1 / W;
    for (let j = 1; j < H; j++) {
      for (let i = 1; i < W; i++) {
        const idx = i + j * ROW;
        div[idx] = -0.5 * h * (uu[idx + 1] - uu[idx - 1] + vv[idx + ROW] - vv[idx - ROW]);
        p[idx] = 0;
      }
    }
    setBnd(0, div);
    setBnd(0, p);
    linSolve(0, p, div, 1, 4, 2);
    for (let j = 1; j < H; j++) {
      for (let i = 1; i < W; i++) {
        const idx = i + j * ROW;
        uu[idx] -= 0.5 * (p[idx + 1] - p[idx - 1]) / h;
        vv[idx] -= 0.5 * (p[idx + ROW] - p[idx - ROW]) / h;
      }
    }
    setBnd(1, uu);
    setBnd(2, vv);
  }
  const p = new Array(SIZE), div = new Array(SIZE);
  for (let i = 0; i < SIZE; i++) { p[i] = 0; div[i] = 0; }
  const dt = 0.1, visc = 0.5, diff = 0.1, steps = 1;
  for (let step = 0; step < steps; step++) {
    for (let i = 0; i < SIZE; i++) { u0[i] = u[i]; v0[i] = v[i]; dens0[i] = dens[i]; }
    linSolve(1, u0, u, visc, dt, 2);
    linSolve(2, v0, v, visc, dt, 2);
    project(u0, v0, p, div);
    for (let i = 0; i < SIZE; i++) { u[i] = u0[i]; v[i] = v0[i]; }
    linSolve(0, dens0, dens, diff, dt, 2);
    advect(0, dens, dens0, u, v, dt);
    advect(1, u, u0, u0, v0, dt);
    advect(2, v, v0, u0, v0, dt);
    project(u, v, p, div);
  }
  let checksum = 0;
  for (let i = 0; i < SIZE; i++) {
    checksum = (checksum + Math.floor(dens[i] * 100) + Math.floor(u[i] * 50) + Math.floor(v[i] * 25)) | 0;
  }
  return checksum | 0;
})()
`;

const cryptoSource = `
(function () {
  const N = 16;
  function Big(seed) {
    this.t = N;
    this.carry = 0;
    for (let i = 0; i < N; i++) {
      seed = (Math.imul(seed, 1664525) + 1013904223) | 0;
      this[i] = seed & 0x3fffffff;
    }
  }
  function Word() {
    for (let i = 0; i < N; i++) this[i] = 0;
    this.t = N;
    this.carry = 0;
  }
  Big.prototype.am = function (x, w, rounds) {
    for (let r = 0; r < rounds; r++) {
      let c = (r * 0x9e37 + 1) & 0x3fffffff;
      const xl = x & 0x3fff;
      const xh = x >> 14;
      for (let i = 0; i < N; i++) {
        const l = this[i] & 0x3fff;
        const h = this[i] >> 14;
        const m = xh * l + h * xl;
        const v = xl * l + ((m & 0x3fff) << 14) + w[i] + c;
        c = (v >> 28) + (m >> 14) + xh * h;
        w[i] = v & 0xfffffff;
      }
      w.carry = c & 0x3fffffff;
      let sh = 0;
      for (let i = 0; i < N; i++) {
        const cur = this[i];
        this[i] = ((cur << 4) | sh) & 0x3fffffff;
        sh = cur >> 26;
      }
      w[0] = (w[0] + (this[0] & 0xff)) & 0x3fffffff;
    }
  };
  const a = new Big(123456789);
  const w = new Word();
  a.am(0x3fff, w, 64);
  let checksum = 0;
  for (let i = 0; i < N; i++) {
    checksum = (checksum + w[i] + a[i]) & 0x3fffffff;
    checksum = (checksum ^ (checksum >> 13)) & 0x3fffffff;
  }
  return checksum | 0;
})()
`;

const oopSource = `
(function () {
  function Packet(task, a, b) {
    this.task = task;
    this.a = a;
    this.b = b;
    this.value = 0;
    this.next = null;
  }
  function Stay() {}
  Stay.prototype.run = function (p) {
    p.value = (p.value + p.a) & 0xffff;
    return p.value;
  };
  function Edit() {}
  Edit.prototype.run = function (p) {
    p.value = (p.value ^ (p.a + p.b)) & 0xffff;
    p.b = (p.b + 1) & 0xff;
    return p.value;
  };
  function Equality() {}
  Equality.prototype.run = function (p) {
    p.a = (p.b - p.value) & 0xffff;
    p.value = (p.value + 1) & 0xffff;
    return p.a;
  };
  function Scale() {}
  Scale.prototype.run = function (p) {
    p.value = (p.value * 3 + p.a) & 0xffff;
    p.a = (p.a + p.b) & 0xffff;
    return p.value;
  };
  const ctors = [Stay, Edit, Equality, Scale];
  const head = { next: null };
  let tail = head;
  for (let i = 0; i < 300; i++) {
    const task = new ctors[i & 3]();
    const p = new Packet(task, i & 0xff, (i * 7) & 0xff);
    tail.next = p;
    tail = p;
  }
  let checksum = 0;
  for (let round = 0; round < 4; round++) {
    let p = head.next;
    let n = 0;
    while (p) {
      const r = p.task.run(p);
      checksum = (checksum + r + p.a + p.b + p.value) & 0x3fffffff;
      n++;
      p = p.next;
    }
    checksum = (checksum + n) & 0x3fffffff;
  }
  return checksum | 0;
})()
`;

const splaySource = `
(function () {
  function Node(key, value) {
    this.key = key;
    this.value = value;
    this.left = null;
    this.right = null;
  }
  function Tree() { this.root = null; }
  Tree.prototype.splay = function (key) {
    if (!this.root) return;
    const dummy = new Node(null, null);
    let left = dummy, right = dummy, cur = this.root;
    while (true) {
      if (key < cur.key) {
        if (!cur.left) break;
        if (key < cur.left.key) {
          const tmp = cur.left;
          cur.left = tmp.right;
          tmp.right = cur;
          cur = tmp;
          if (!cur.left) break;
        }
        right.left = cur;
        right = cur;
        cur = cur.left;
      } else if (key > cur.key) {
        if (!cur.right) break;
        if (key > cur.right.key) {
          const tmp = cur.right;
          cur.right = tmp.left;
          tmp.left = cur;
          cur = tmp;
          if (!cur.right) break;
        }
        left.right = cur;
        left = cur;
        cur = cur.right;
      } else {
        break;
      }
    }
    left.right = cur.left;
    right.left = cur.right;
    cur.left = dummy.right;
    cur.right = dummy.left;
    this.root = cur;
  };
  Tree.prototype.insert = function (key, value) {
    if (!this.root) {
      this.root = new Node(key, value);
      return true;
    }
    this.splay(key);
    if (this.root.key === key) {
      this.root.value = value;
      return false;
    }
    const node = new Node(key, value);
    if (key > this.root.key) {
      node.left = this.root;
      node.right = this.root.right;
      this.root.right = null;
    } else {
      node.right = this.root;
      node.left = this.root.left;
      this.root.left = null;
    }
    this.root = node;
    return true;
  };
  Tree.prototype.find = function (key) {
    if (!this.root) return null;
    this.splay(key);
    return this.root.key === key ? this.root : null;
  };
  Tree.prototype.remove = function (key) {
    if (!this.root) return null;
    this.splay(key);
    if (this.root.key !== key) return null;
    const removed = this.root;
    if (!this.root.left) {
      this.root = this.root.right;
    } else {
      const right = this.root.right;
      this.root = this.root.left;
      this.splay(key);
      this.root.right = right;
    }
    removed.left = null;
    removed.right = null;
    return removed;
  };
  const tree = new Tree();
  let seed = 0x1234567;
  let checksum = 0;
  function nextKey() {
    seed = (Math.imul(seed, 1103515245) + 12345) | 0;
    return (seed >>> 8) & 0xff;
  }
  for (let round = 0; round < 2; round++) {
    for (let i = 0; i < 100; i++) {
      const k = nextKey();
      if (i & 1) {
        const found = tree.find(k);
        checksum = (checksum + (found ? found.value : 0)) & 0x3fffffff;
      } else {
        tree.insert(k, (k * 3 + round) & 0xffff);
        checksum = (checksum + tree.root.value) & 0x3fffffff;
      }
    }
    for (let i = 0; i < 70; i++) {
      const k = nextKey();
      const removed = tree.remove(k);
      checksum = (checksum + (removed ? removed.value : 0)) & 0x3fffffff;
    }
  }
  checksum = (checksum + (tree.root ? tree.root.key : 0)) & 0x3fffffff;
  return checksum | 0;
})()
`;

const spaSource = `
(function () {
  const words = [];
  for (let i = 0; i < 120; i++) {
    const suffix = i % 3 === 0 ? " alpha" : i % 3 === 1 ? " beta" : " gamma";
    words.push("item" + ((i * 17) % 1000) + suffix);
  }
  let checksum = 0;
  for (let round = 0; round < 4; round++) {
    const filtered = words.filter(function (w, i) { return ((i + round) & 1) === 0; });
    const mapped = filtered.map(function (w, i) { return w.toUpperCase() + ":" + (i + round); });
    const reduced = mapped.reduce(function (acc, s, i) {
      return (acc + s.length * (i + 1)) & 0x3fffffff;
    }, 0);
    const joined = mapped.join("|");
    const replaced = joined.replace(/[0-9]+/g, function (m) {
      return String(Number(m) + round);
    });
    const base = { round: round, count: mapped.length, total: reduced };
    const spread = { ...base, tag: "r" + round, extra: true };
    const assigned = Object.assign({}, spread, {
      len: replaced.length,
      tail: replaced.slice(-32),
    });
    const json = JSON.stringify(assigned);
    const parsed = JSON.parse(json);
    checksum = (checksum + parsed.count + parsed.total + parsed.len + parsed.round) & 0x3fffffff;
    checksum = (checksum + parsed.tail.charCodeAt(0) + json.length) & 0x3fffffff;
  }
  return checksum | 0;
})()
`;

function compileSource() {
  const chunks = [];
  const count = 80;
  for (let i = 0; i < count; i++) {
    chunks.push(`
class Model${i} {
  constructor(seed) {
    this.seed = seed;
    this.items = [];
  }
  push(value) {
    this.items.push({ id: value, label: "m${i}:" + value, active: (value & 1) === 0 });
    return this;
  }
  total(scale) {
    scale = scale || 1;
    let sum = 0;
    for (let i = 0; i < this.items.length; i++) {
      const item = this.items[i];
      if (item.active) sum += item.id * scale;
      else sum -= item.id;
    }
    return sum | 0;
  }
  matches(text) {
    return /^[a-z]+[0-9]+$/.test(text);
  }
}
const make${i} = (count) => {
  const model = new Model${i}(${i});
  for (let j = 0; j < count; j++) model.push((j * ${i + 3} + 7) & 0x3ff);
  return model;
};
function helper${i}(values) {
  const mapped = values.map((value) => ({ value: value, square: (value * value) | 0 }));
  const reduced = mapped.reduce((acc, item) => (acc + item.square) | 0, 0);
  const labels = mapped.map((item) => "h${i}:" + item.value);
  return { reduced: reduced, tag: labels.join(",") };
}
`);
  }
  const makers = [];
  const helpers = [];
  for (let i = 0; i < count; i++) {
    makers.push("make" + i);
    helpers.push("helper" + i);
  }
  const footer = `
const makers = [${makers.join(", ")}];
const helpers = [${helpers.join(", ")}];
let checksum = 0;
for (let i = 0; i < makers.length; i++) {
  const model = makers[i]((i & 3) + 1);
  const helper = helpers[i]([i, i + 1, i + 2]);
  checksum = (checksum + model.total((i & 7) + 1) + helper.reduced) & 0x3fffffff;
  if (!model.matches("item" + i)) checksum = (checksum + 1) & 0x3fffffff;
}
checksum | 0;
`;
  return chunks.join("") + footer;
}

const aquariumSource = `
(function () {
  function mul4(a, b, out) {
    for (let c = 0; c < 4; c++) {
      const b0 = b[c * 4], b1 = b[c * 4 + 1], b2 = b[c * 4 + 2], b3 = b[c * 4 + 3];
      out[c * 4]     = a[0] * b0 + a[4] * b1 + a[8]  * b2 + a[12] * b3;
      out[c * 4 + 1] = a[1] * b0 + a[5] * b1 + a[9]  * b2 + a[13] * b3;
      out[c * 4 + 2] = a[2] * b0 + a[6] * b1 + a[10] * b2 + a[14] * b3;
      out[c * 4 + 3] = a[3] * b0 + a[7] * b1 + a[11] * b2 + a[15] * b3;
    }
    return out;
  }
  function perspective(fov, aspect, near, far, out) {
    const f = 1 / Math.tan(fov * 0.5), nf = 1 / (near - far);
    out.fill(0);
    out[0] = f / aspect; out[5] = f;
    out[10] = (far + near) * nf; out[11] = -1;
    out[14] = 2 * far * near * nf;
    return out;
  }
  function lookAt(eye, target, up, out) {
    let zx = eye[0] - target[0], zy = eye[1] - target[1], zz = eye[2] - target[2];
    let len = 1 / Math.hypot(zx, zy, zz);
    zx *= len; zy *= len; zz *= len;
    let xx = up[1] * zz - up[2] * zy;
    let xy = up[2] * zx - up[0] * zz;
    let xz = up[0] * zy - up[1] * zx;
    len = 1 / Math.hypot(xx, xy, xz);
    xx *= len; xy *= len; xz *= len;
    const yx = zy * xz - zz * xy, yy = zz * xx - zx * xz, yz = zx * xy - zy * xx;
    out[0] = xx; out[1] = yx; out[2] = zx; out[3] = 0;
    out[4] = xy; out[5] = yy; out[6] = zy; out[7] = 0;
    out[8] = xz; out[9] = yz; out[10] = zz; out[11] = 0;
    out[12] = -(xx * eye[0] + xy * eye[1] + xz * eye[2]);
    out[13] = -(yx * eye[0] + yy * eye[1] + yz * eye[2]);
    out[14] = -(zx * eye[0] + zy * eye[1] + zz * eye[2]);
    out[15] = 1;
    return out;
  }
  const proj = perspective(1.0472, 16 / 9, 0.1, 500, new Float32Array(16));
  const view = new Float32Array(16), vp = new Float32Array(16);
  const world = new Float32Array(16), mvp = new Float32Array(16);
  const eye = new Float32Array(3), target = new Float32Array(3), up = new Float32Array([0, 1, 0]);
  const fish = [];
  for (let i = 0; i < 64; i++) {
    fish.push({
      radius: 8 + (i % 11) * 1.5,
      speed: 0.4 + (i % 7) * 0.12,
      height: ((i % 9) - 4) * 1.2,
      phase: i * 0.37,
      scale: 0.6 + (i % 5) * 0.15,
    });
  }
  let checksum = 0;
  for (let frame = 0; frame < 6; frame++) {
    const t = frame * 0.16;
    eye[0] = Math.sin(t) * 28; eye[1] = 4 + Math.cos(t * 0.5) * 2; eye[2] = Math.cos(t) * 28;
    target[0] = Math.sin(t + 0.4) * 5; target[1] = 0; target[2] = Math.cos(t + 0.4) * 5;
    lookAt(eye, target, up, view);
    mul4(proj, view, vp);
    for (let i = 0; i < fish.length; i++) {
      const f = fish[i];
      const ang = t * f.speed + f.phase;
      const ca = Math.cos(ang), sa = Math.sin(ang), s = f.scale;
      world[0] = ca * s; world[1] = 0; world[2] = -sa * s; world[3] = 0;
      world[4] = 0;      world[5] = s; world[6] = 0;       world[7] = 0;
      world[8] = sa * s; world[9] = 0; world[10] = ca * s; world[11] = 0;
      world[12] = ca * f.radius;
      world[13] = f.height + Math.sin(ang * 2) * 0.8;
      world[14] = sa * f.radius;
      world[15] = 1;
      mul4(vp, world, mvp);
      checksum = (checksum + Math.round(mvp[0] * 1000) + Math.round(mvp[12] * 100) + Math.round(mvp[14] * 100)) | 0;
    }
  }
  return checksum | 0;
})()
`;

const rxjsSource = `
(function () {
  class Observable {
    constructor(subscribe) { this._subscribe = subscribe; }
    subscribe(observer) {
      const obs = typeof observer === "function"
        ? { next: observer, error(e) { throw e; }, complete() {} }
        : observer;
      return this._subscribe(obs);
    }
    pipe(...ops) {
      let cur = this;
      for (let i = 0; i < ops.length; i++) cur = ops[i](cur);
      return cur;
    }
  }
  const from = (arr) => new Observable((obs) => {
    for (let i = 0; i < arr.length; i++) obs.next(arr[i]);
    obs.complete();
  });
  const filter = (pred) => (src) => new Observable((obs) => {
    let idx = 0;
    return src.subscribe({
      next(v) { if (pred(v, idx++)) obs.next(v); },
      error(e) { obs.error(e); },
      complete() { obs.complete(); },
    });
  });
  const map = (proj) => (src) => new Observable((obs) => {
    let idx = 0;
    return src.subscribe({
      next(v) { obs.next(proj(v, idx++)); },
      error(e) { obs.error(e); },
      complete() { obs.complete(); },
    });
  });
  const mergeMap = (proj) => (src) => new Observable((obs) => {
    let idx = 0;
    return src.subscribe({
      next(v) {
        proj(v, idx++).subscribe({
          next(iv) { obs.next(iv); },
          error(e) { obs.error(e); },
          complete() {},
        });
      },
      error(e) { obs.error(e); },
      complete() { obs.complete(); },
    });
  });
  const scan = (accFn, seed) => (src) => new Observable((obs) => {
    let acc = seed, idx = 0;
    return src.subscribe({
      next(v) { acc = accFn(acc, v, idx++); obs.next(acc); },
      error(e) { obs.error(e); },
      complete() { obs.complete(); },
    });
  });
  const events = [];
  for (let i = 0; i < 160; i++) {
    events.push(JSON.stringify({
      id: i,
      kind: i % 3 === 0 ? "click" : i % 3 === 1 ? "input" : "tick",
      payload: { x: (i * 13) & 0xff, y: (i * 29) & 0xff, tags: ["a" + (i & 7), "b" + ((i >> 2) & 7)] },
    }));
  }
  let checksum = 0;
  for (let round = 0; round < 3; round++) {
    const out = [];
    from(events)
      .pipe(
        map((raw) => JSON.parse(raw)),
        filter((ev) => ev.kind !== "tick"),
        mergeMap((ev) => from(ev.payload.tags).pipe(
          map((tag) => ({ id: ev.id, score: (ev.payload.x + ev.payload.y + round) * tag.length, tag })),
        )),
        scan((acc, item) => ({
          sum: (acc.sum + item.score + item.id) & 0x3fffffff,
          count: acc.count + 1,
          last: item.tag,
        }), { sum: 0, count: 0, last: "" }),
      )
      .subscribe((state) => {
        if ((state.count & 15) === 0) out.push(JSON.stringify(state));
      });
    const last = JSON.parse(out[out.length - 1]);
    checksum = (checksum + last.sum + last.count + out.length + last.last.charCodeAt(0)) & 0x3fffffff;
  }
  return checksum | 0;
})()
`;

const deltaBlueSource = `
(function () {
  class OrderedCollection {
    constructor() {
      this.elms = [];
    }
    add(elm) {
      this.elms.push(elm);
    }
    at(index) {
      return this.elms[index];
    }
    size() {
      return this.elms.length;
    }
    removeFirst() {
      return this.elms.pop();
    }
    remove(elm) {
      let index = 0;
      for (let i = 0; i < this.elms.length; i++) {
        if (this.elms[i] !== elm) this.elms[index++] = this.elms[i];
      }
      this.elms.length = index;
    }
  }
  class Strength {
    constructor(strength, name) {
      this.strength = strength;
      this.name = name;
    }
    static stronger(a, b) {
      return a.strength < b.strength ? a : b;
    }
    static weaker(a, b) {
      return a.strength > b.strength ? a : b;
    }
    static of(v) {
      if (v <= Strength.REQUIRED.strength) return Strength.REQUIRED;
      if (v <= Strength.STRONG_PREFERRED.strength) return Strength.STRONG_PREFERRED;
      if (v <= Strength.PREFERRED.strength) return Strength.PREFERRED;
      if (v <= Strength.WEAK_DEFAULT.strength) return Strength.WEAK_DEFAULT;
      return Strength.WEAKEST;
    }
  }
  Strength.REQUIRED = new Strength(0, "required");
  Strength.STRONG_PREFERRED = new Strength(1, "strongPreferred");
  Strength.PREFERRED = new Strength(2, "preferred");
  Strength.WEAK_DEFAULT = new Strength(3, "weakDefault");
  Strength.WEAKEST = new Strength(4, "weakest");
  class Variable {
    constructor(name, value) {
      this.name = name;
      this.value = value === undefined ? 0 : value;
      this.constraints = [];
      this.determinedBy = null;
      this.mark = 0;
      this.walkStrength = Strength.WEAKEST;
      this.stay = true;
    }
    addConstraint(c) {
      this.constraints.push(c);
    }
    removeConstraint(c) {
      const idx = this.constraints.indexOf(c);
      if (idx >= 0) this.constraints.splice(idx, 1);
    }
  }
  class Constraint {
    constructor(strength) {
      this.strength = strength;
      this.variable = null;
      this.order = 0;
      this.planMark = 0;
    }
    addToGraph() {}
    removeFromGraph() {}
    inputs() {
      return [];
    }
    output() {
      return this.variable;
    }
    isSatisfied() {
      return this.variable !== null && this.variable.determinedBy === this;
    }
    recalculate() {
      const out = this.output();
      if (out !== null) {
        out.walkStrength = this.strength;
        out.determinedBy = this;
      }
    }
    execute() {}
    trySatisfy(planner) {
      return false;
    }
    collectVariables(out) {}
  }
  class UnaryConstraint extends Constraint {
    constructor(v, strength) {
      super(strength);
      this.myOutput = v;
      this.satisfied = false;
      this.addToGraph();
    }
    addToGraph() {
      this.myOutput.addConstraint(this);
    }
    removeFromGraph() {
      this.myOutput.removeConstraint(this);
    }
    output() {
      return this.myOutput;
    }
    isSatisfied() {
      return this.myOutput.determinedBy === this;
    }
    recalculate() {
      this.myOutput.walkStrength = this.strength;
      this.myOutput.determinedBy = this;
      this.satisfied = true;
    }
    trySatisfy(planner) {
      const v = this.myOutput;
      if (v.determinedBy === this) return false;
      if (v.determinedBy === null || this.strength.strength < v.walkStrength.strength) {
        this.recalculate();
        return true;
      }
      this.satisfied = false;
      return false;
    }
    collectVariables(out) {
      out.push(this.myOutput);
    }
  }
  class EditConstraint extends UnaryConstraint {
    constructor(v, strength) {
      super(v, strength);
    }
    execute() {}
  }
  class StayConstraint extends UnaryConstraint {
    constructor(v, strength) {
      super(v, strength);
    }
    execute() {}
  }
  class BinaryConstraint extends Constraint {
    constructor(v1, v2, strength) {
      super(strength);
      this.v1 = v1;
      this.v2 = v2;
      this.direction = 0;
      this.addToGraph();
    }
    addToGraph() {
      this.v1.addConstraint(this);
      this.v2.addConstraint(this);
    }
    removeFromGraph() {
      this.v1.removeConstraint(this);
      this.v2.removeConstraint(this);
    }
    output() {
      return this.direction === 1 ? this.v1 : this.v2;
    }
    inputs() {
      const out = this.output();
      return [out === this.v1 ? this.v2 : this.v1];
    }
    isSatisfied() {
      return this.direction !== 0 && this.output().determinedBy === this;
    }
    recalculate() {
      const out = this.output();
      const input = out === this.v1 ? this.v2 : this.v1;
      out.walkStrength = Strength.weaker(this.strength, input.walkStrength);
      out.determinedBy = this;
    }
    trySatisfy(planner) {
      const d1 = this.v1.determinedBy;
      const d2 = this.v2.determinedBy;
      let direction = 0;
      if (d1 !== null && (d2 === null || this.strength.strength < this.v2.walkStrength.strength)) {
        direction = 2;
      } else if (
        d2 !== null &&
        (d1 === null || this.strength.strength < this.v1.walkStrength.strength)
      ) {
        direction = 1;
      }
      if (direction === 0) {
        this.direction = 0;
        this.variable = null;
        return false;
      }
      const out = direction === 1 ? this.v1 : this.v2;
      if (out.determinedBy === this) return false;
      this.direction = direction;
      this.variable = out;
      this.recalculate();
      return true;
    }
    collectVariables(out) {
      out.push(this.v1);
      out.push(this.v2);
    }
  }
  class EqualityConstraint extends BinaryConstraint {
    constructor(v1, v2, strength) {
      super(v1, v2, strength);
    }
    execute() {
      if (this.direction === 1) this.v1.value = this.v2.value;
      else if (this.direction === 2) this.v2.value = this.v1.value;
    }
  }
  class ScaleConstraint extends BinaryConstraint {
    constructor(src, scale, offset, dest, strength) {
      super(src, dest, strength);
      this.scale = scale;
      this.offset = offset;
    }
    execute() {
      if (this.direction === 1) {
        this.v1.value = (this.v2.value - this.offset) / this.scale;
      } else if (this.direction === 2) {
        this.v2.value = this.v1.value * this.scale + this.offset;
      }
    }
  }
  class Planner {
    constructor() {
      this.variables = new OrderedCollection();
      this.constraints = [];
      this.plan = [];
      this.currentMark = 0;
      this.nextOrder = 0;
    }
    addConstraint(c) {
      c.order = this.nextOrder++;
      this.constraints.push(c);
      this.solve();
      return c;
    }
    removeConstraint(c) {
      const idx = this.constraints.indexOf(c);
      if (idx >= 0) this.constraints.splice(idx, 1);
      c.removeFromGraph();
      this.solve();
    }
    newMark() {
      return ++this.currentMark;
    }
    solve() {
      const mark = this.newMark();
      for (let i = 0; i < this.variables.size(); i++) {
        const v = this.variables.at(i);
        v.determinedBy = null;
        v.walkStrength = Strength.WEAKEST;
        v.mark = 0;
      }
      const ordered = this.constraints.slice();
      ordered.sort(function (a, b) {
        return a.strength.strength - b.strength.strength || a.order - b.order;
      });
      for (let pass = 0; pass < 8; pass++) {
        let changed = false;
        for (let i = 0; i < ordered.length; i++) {
          if (ordered[i].trySatisfy(this)) changed = true;
        }
        if (!changed) break;
      }
      this.plan = [];
      for (let i = 0; i < this.constraints.length; i++) this.constraints[i].planMark = 0;
      const plan = this.plan;
      const visit = function (c) {
        if (c.planMark !== 0) return;
        c.planMark = 1;
        const ins = c.inputs();
        for (let i = 0; i < ins.length; i++) {
          const d = ins[i].determinedBy;
          if (d !== null && d !== c) visit(d);
        }
        c.planMark = 2;
        plan.push(c);
      };
      for (let i = 0; i < this.constraints.length; i++) {
        const c = this.constraints[i];
        if (c.isSatisfied()) visit(c);
      }
      this.lastMark = mark;
    }
    executePlan() {
      const plan = this.plan;
      for (let i = 0; i < plan.length; i++) plan[i].execute();
      return plan.length;
    }
    chainTest(n, offset) {
      const vars = [];
      let prev = null;
      for (let i = 0; i <= n; i++) {
        const v = new Variable("v" + i, offset + i);
        vars.push(v);
        this.variables.add(v);
        if (prev !== null) this.addConstraint(new EqualityConstraint(prev, v, Strength.REQUIRED));
        prev = v;
      }
      for (let i = 0; i <= n; i++) {
        this.addConstraint(new StayConstraint(vars[i], Strength.WEAK_DEFAULT));
      }
      const edit = new EditConstraint(vars[0], Strength.PREFERRED);
      this.addConstraint(edit);
      let sum = 0;
      for (let i = 0; i < 8; i++) {
        vars[0].value = i * 3 - 7 + offset;
        const ran = this.executePlan();
        sum = (sum + vars[n].value + ran) | 0;
      }
      this.removeConstraint(edit);
      vars[0].value = 42 + offset;
      this.executePlan();
      sum = (sum + vars[n].value) | 0;
      return sum;
    }
    projectionTest(n, scale, offset) {
      const vars = [];
      for (let i = 0; i < n; i++) {
        const v = new Variable("p" + i, 0);
        vars.push(v);
        this.variables.add(v);
      }
      for (let i = 1; i < n; i++) {
        this.addConstraint(new ScaleConstraint(vars[i - 1], scale, offset, vars[i], Strength.REQUIRED));
        this.addConstraint(new StayConstraint(vars[i - 1], Strength.WEAK_DEFAULT));
      }
      this.addConstraint(new StayConstraint(vars[n - 1], Strength.WEAK_DEFAULT));
      const edit = new EditConstraint(vars[n - 1], Strength.STRONG_PREFERRED);
      this.addConstraint(edit);
      let sum = 0;
      for (let round = 0; round < 4; round++) {
        const start = (16 * (round + 1) + offset) * 2;
        vars[n - 1].value = start;
        this.executePlan();
        sum = (sum + vars[0].value) | 0;
      }
      this.removeConstraint(edit);
      this.executePlan();
      sum = (sum + vars[0].value) | 0;
      return sum;
    }
  }
  let checksum = 0;
  for (let round = 0; round < 2; round++) {
    const chain = new Planner();
    const chainSum = chain.chainTest(5 + round, round * 5);
    const proj = new Planner();
    const projSum = proj.projectionTest(6, 2, round);
    checksum = (checksum * 31 + chainSum * 7 + projSum * 13 + chain.plan.length + proj.plan.length) | 0;
    const s = Strength.of(round + 1);
    checksum = (checksum + Strength.stronger(s, Strength.PREFERRED).strength * 3) | 0;
    checksum = (checksum + Strength.weaker(s, Strength.WEAK_DEFAULT).strength * 5) | 0;
  }
  return checksum | 0;
})()
`;

const raytraceSource = `
(function () {
  class Vector {
    constructor(x, y, z) {
      this.x = x;
      this.y = y;
      this.z = z;
    }
    add(v) {
      return new Vector(this.x + v.x, this.y + v.y, this.z + v.z);
    }
    sub(v) {
      return new Vector(this.x - v.x, this.y - v.y, this.z - v.z);
    }
    mul(s) {
      return new Vector(this.x * s, this.y * s, this.z * s);
    }
    dot(v) {
      return this.x * v.x + this.y * v.y + this.z * v.z;
    }
    length() {
      return Math.sqrt(this.dot(this));
    }
    normalize() {
      const len = this.length();
      if (len === 0) return new Vector(0, 0, 0);
      return new Vector(this.x / len, this.y / len, this.z / len);
    }
  }
  class Color {
    constructor(r, g, b) {
      this.r = r;
      this.g = g;
      this.b = b;
    }
    add(c) {
      return new Color(this.r + c.r, this.g + c.g, this.b + c.b);
    }
    mul(s) {
      return new Color(this.r * s, this.g * s, this.b * s);
    }
    mulColor(c) {
      return new Color(this.r * c.r, this.g * c.g, this.b * c.b);
    }
  }
  class Ray {
    constructor(origin, direction) {
      this.origin = origin;
      this.direction = direction;
    }
  }
  class Material {
    constructor(diffuse, specular, reflect, power) {
      this.diffuse = diffuse;
      this.specular = specular;
      this.reflect = reflect;
      this.power = power;
    }
  }
  class Sphere {
    constructor(center, radius, material) {
      this.center = center;
      this.radius = radius;
      this.material = material;
    }
    intersect(ray) {
      const oc = ray.origin.sub(this.center);
      const a = ray.direction.dot(ray.direction);
      const b = 2 * oc.dot(ray.direction);
      const c = oc.dot(oc) - this.radius * this.radius;
      const disc = b * b - 4 * a * c;
      if (disc < 0) return null;
      const sq = Math.sqrt(disc);
      const t1 = (-b - sq) / (2 * a);
      const t2 = (-b + sq) / (2 * a);
      const t = t1 > 0.001 ? t1 : t2;
      if (t <= 0.001) return null;
      const point = ray.origin.add(ray.direction.mul(t));
      const normal = point.sub(this.center).normalize();
      return { object: this, dist: t, point: point, normal: normal };
    }
  }
  class Plane {
    constructor(normal, offset, material) {
      this.normal = normal;
      this.offset = offset;
      this.material = material;
    }
    intersect(ray) {
      const denom = this.normal.dot(ray.direction);
      if (denom > 0) return null;
      const t = (this.offset - this.normal.dot(ray.origin)) / denom;
      if (t <= 0.001) return null;
      const point = ray.origin.add(ray.direction.mul(t));
      return { object: this, dist: t, point: point, normal: this.normal };
    }
  }
  class Light {
    constructor(position, color) {
      this.position = position;
      this.color = color;
    }
  }
  class Scene {
    constructor() {
      this.objects = [];
      this.lights = [];
    }
    add(obj) {
      this.objects.push(obj);
    }
    addLight(light) {
      this.lights.push(light);
    }
    intersect(ray) {
      let best = null;
      for (let i = 0; i < this.objects.length; i++) {
        const hit = this.objects[i].intersect(ray);
        if (hit !== null && (best === null || hit.dist < best.dist)) best = hit;
      }
      return best;
    }
    trace(ray, depth) {
      if (depth <= 0) return new Color(0, 0, 0);
      const hit = this.intersect(ray);
      if (hit === null) return new Color(0.02, 0.03, 0.05);
      const material = hit.object.material;
      let color = material.diffuse.mul(0.08);
      for (let i = 0; i < this.lights.length; i++) {
        const light = this.lights[i];
        const toLight = light.position.sub(hit.point);
        const lightDir = toLight.normalize();
        const lambert = hit.normal.dot(lightDir);
        if (lambert > 0) {
          const shadowRay = new Ray(hit.point.add(hit.normal.mul(0.001)), lightDir);
          const occluder = this.intersect(shadowRay);
          if (occluder === null || occluder.dist > toLight.length()) {
            color = color.add(material.diffuse.mulColor(light.color).mul(lambert));
            const viewDir = ray.direction.mul(-1).normalize();
            const half = lightDir.add(viewDir).normalize();
            const spec = hit.normal.dot(half);
            if (spec > 0) {
              let sp = 1;
              for (let p = 0; p < material.power; p++) sp *= spec;
              color = color.add(material.specular.mul(sp));
            }
          }
        }
      }
      if (material.reflect > 0) {
        const view = ray.direction;
        const reflectDir = view.sub(hit.normal.mul(2 * view.dot(hit.normal))).normalize();
        const reflected = this.trace(
          new Ray(hit.point.add(hit.normal.mul(0.001)), reflectDir),
          depth - 1,
        );
        color = color.add(reflected.mul(material.reflect));
      }
      return color;
    }
  }
  const scene = new Scene();
  const mat1 = new Material(new Color(0.9, 0.2, 0.2), new Color(0.8, 0.8, 0.8), 0.35, 8);
  const mat2 = new Material(new Color(0.2, 0.8, 0.3), new Color(0.7, 0.7, 0.7), 0.25, 6);
  const mat3 = new Material(new Color(0.2, 0.4, 0.9), new Color(0.9, 0.9, 0.9), 0.5, 12);
  const matFloor = new Material(new Color(0.5, 0.5, 0.55), new Color(0.2, 0.2, 0.2), 0.15, 4);
  scene.add(new Sphere(new Vector(-1.2, 0.4, -3.5), 0.9, mat1));
  scene.add(new Sphere(new Vector(0.8, 0.2, -4.2), 0.7, mat2));
  scene.add(new Sphere(new Vector(0.1, 1.3, -5.5), 1.0, mat3));
  scene.add(new Plane(new Vector(0, 1, 0), -1.0, matFloor));
  scene.addLight(new Light(new Vector(-5, 6, -1), new Color(1.0, 0.95, 0.85)));
  scene.addLight(new Light(new Vector(4, 3, -6), new Color(0.3, 0.4, 0.7)));
  const W = 12;
  const H = 12;
  let checksum = 0;
  for (let y = 0; y < H; y++) {
    for (let x = 0; x < W; x++) {
      const px = ((x + 0.5) / W) * 2 - 1;
      const py = 1 - ((y + 0.5) / H) * 2;
      const dir = new Vector(px * 0.9, py * 0.9, -1.2).normalize();
      const color = scene.trace(new Ray(new Vector(0, 0.5, 0), dir), 2);
      const r = Math.floor(Math.min(1, Math.max(0, color.r)) * 255);
      const g = Math.floor(Math.min(1, Math.max(0, color.g)) * 255);
      const b = Math.floor(Math.min(1, Math.max(0, color.b)) * 255);
      checksum = (checksum * 31 + r * 3 + g * 5 + b * 7 + x + y) | 0;
    }
  }
  return checksum | 0;
})()
`;

const earleySource = `
(function () {
  class Sym {
    constructor(name, id) {
      this.name = name;
      this.id = id;
    }
  }
  const symbolTable = [];
  const symbolIds = new Map();
  function intern(name) {
    let id = symbolIds.get(name);
    if (id === undefined) {
      id = symbolTable.length;
      symbolTable.push(new Sym(name, id));
      symbolIds.set(name, id);
    }
    return symbolTable[id];
  }
  class Cons {
    constructor(head, tail) {
      this.head = head;
      this.tail = tail;
    }
  }
  function cons(h, t) {
    return new Cons(h, t);
  }
  function list() {
    let acc = null;
    for (let i = arguments.length - 1; i >= 0; i--) acc = new Cons(arguments[i], acc);
    return acc;
  }
  function car(x) {
    return x === null ? null : x.head;
  }
  function cdr(x) {
    return x === null ? null : x.tail;
  }
  function isCons(x) {
    return x instanceof Cons;
  }
  function isAtom(x) {
    return !(x instanceof Cons);
  }
  function termEqual(a, b) {
    if (a === b) return true;
    if (isCons(a) && isCons(b)) {
      return termEqual(a.head, b.head) && termEqual(a.tail, b.tail);
    }
    if (a instanceof Sym && b instanceof Sym) return a.id === b.id;
    return false;
  }
  function foldTerm(t, f, acc) {
    if (isAtom(t)) return f(acc, t);
    return foldTerm(t.tail, f, foldTerm(t.head, f, acc));
  }
  function mapTerm(t, f) {
    if (isAtom(t)) return f(t);
    return new Cons(mapTerm(t.head, f), mapTerm(t.tail, f));
  }
  const S = {};
  const names = ["add", "mul", "sub", "neg", "pow", "eq", "x", "y", "z", "a", "b", "c"];
  for (let i = 0; i < names.length; i++) S[names[i]] = intern(names[i]);
  const atoms = [S.x, S.y, S.z, S.a, S.b, S.c];
  function makeUn(name, a) {
    return list(S[name], a);
  }
  function makeOp(name, a, b) {
    return list(S[name], a, b);
  }
  function isOp(t, sym) {
    return isCons(t) && car(t) === sym;
  }
  function intPow(base, exp) {
    let result = 1;
    for (let i = 0; i < exp; i++) result = Math.imul(result, base);
    return result;
  }
  function rewrite(term, depth) {
    if (depth > 24 || isAtom(term)) return term;
    const op = car(term);
    const args = cdr(term);
    if (op === S.add || op === S.mul || op === S.sub || op === S.eq) {
      const a = rewrite(car(args), depth + 1);
      const b = rewrite(car(cdr(args)), depth + 1);
      if (op === S.add) {
        if (typeof a === "number" && typeof b === "number") return (a + b) | 0;
        if (a === 0) return b;
        if (b === 0) return a;
        if (isOp(a, S.neg) && termEqual(car(cdr(a)), b)) return 0;
        if (isOp(b, S.neg) && termEqual(car(cdr(b)), a)) return 0;
        if (typeof a === "number" && typeof b !== "number") return makeOp("add", b, a);
        return makeOp("add", a, b);
      }
      if (op === S.mul) {
        if (typeof a === "number" && typeof b === "number") return Math.imul(a, b);
        if (a === 0 || b === 0) return 0;
        if (a === 1) return b;
        if (b === 1) return a;
        if (typeof a === "number" && typeof b !== "number") return makeOp("mul", b, a);
        if (termEqual(a, b)) return makeOp("pow", a, 2);
        return makeOp("mul", a, b);
      }
      if (op === S.sub) {
        if (typeof a === "number" && typeof b === "number") return (a - b) | 0;
        if (b === 0) return a;
        if (termEqual(a, b)) return 0;
        return makeOp("add", a, makeUn("neg", b));
      }
      if (typeof a === "number" && typeof b === "number") return a === b ? 1 : 0;
      return makeOp("eq", a, b);
    }
    if (op === S.neg) {
      const a = rewrite(car(args), depth + 1);
      if (typeof a === "number") return (-a) | 0;
      if (isOp(a, S.neg)) return car(cdr(a));
      if (isOp(a, S.add)) {
        return makeOp("add", makeUn("neg", car(cdr(a))), makeUn("neg", car(cdr(cdr(a)))));
      }
      return makeUn("neg", a);
    }
    if (op === S.pow) {
      const a = rewrite(car(args), depth + 1);
      const b = rewrite(car(cdr(args)), depth + 1);
      if (typeof a === "number" && typeof b === "number" && b >= 0 && b < 8) {
        return intPow(a, b);
      }
      if (b === 1) return a;
      if (b === 0) return 1;
      return makeOp("pow", a, b);
    }
    return term;
  }
  class Rng {
    constructor(seed) {
      this.seed = seed | 0;
    }
    next() {
      this.seed = (Math.imul(this.seed, 1664525) + 1013904223) | 0;
      return (this.seed >>> 16) & 0x7fff;
    }
  }
  function genTerm(rng, depth) {
    if (depth <= 0) {
      if (rng.next() % 3 === 0) return (rng.next() % 17) - 8;
      return atoms[rng.next() % atoms.length];
    }
    const k = rng.next() % 7;
    if (k === 0) return makeUn("neg", genTerm(rng, depth - 1));
    if (k === 1) return makeOp("add", genTerm(rng, depth - 1), genTerm(rng, depth - 1));
    if (k === 2) return makeOp("mul", genTerm(rng, depth - 1), genTerm(rng, depth - 1));
    if (k === 3) return makeOp("sub", genTerm(rng, depth - 1), genTerm(rng, depth - 1));
    if (k === 4) return makeOp("eq", genTerm(rng, depth - 1), genTerm(rng, depth - 1));
    if (k === 5) return makeOp("pow", genTerm(rng, depth - 1), 2);
    return genTerm(rng, depth - 1);
  }
  function hashTerm(acc, atom) {
    if (typeof atom === "number") return (Math.imul(acc, 33) + atom) | 0;
    if (atom instanceof Sym) return (Math.imul(acc, 33) + atom.id + 7) | 0;
    return acc;
  }
  const rng = new Rng(0x2f6e2b1);
  const graph = [];
  let checksum = 0;
  for (let round = 0; round < 2; round++) {
    for (let i = 0; i < 24; i++) {
      const term = genTerm(rng, 3);
      const rewritten = rewrite(rewrite(term, 0), 0);
      graph.push(rewritten);
      const mapped = mapTerm(rewritten, function (atom) {
        if (typeof atom === "number") return (atom + round) | 0;
        return atom;
      });
      const hash = foldTerm(mapped, hashTerm, round + 1);
      checksum = (checksum * 31 + hash + symbolTable.length) | 0;
    }
    let foldSum = 0;
    const countAtoms = function (acc, atom) {
      if (typeof atom === "number") return (acc + atom + 1) | 0;
      return (acc + 3) | 0;
    };
    for (let i = 0; i < graph.length; i += 7) {
      foldSum = (foldSum + foldTerm(graph[i], countAtoms, 0)) | 0;
    }
    checksum = (checksum + foldSum + graph.length) | 0;
  }
  return checksum | 0;
})()
`;

const regexpSource = `
(function () {
  let checksum = 0;
  function mix(x) {
    checksum = (Math.imul(checksum, 31) + (x | 0)) | 0;
  }
  const html = [
    '<div class="card" data-id="42"><a href="https://example.com/path?x=1&y=2">Link &amp; text</a>',
    '<img src="/img/a.png" alt=\\'pic\\' width=320 height=200 />',
    '<section id="main" class=box><p data-role="note">hello</p><br><input type="text" value="a b"></section>',
    '<ul><li class="item">one</li><li class="item active">two</li><li>three</li></ul>',
    '<script type="text/javascript">var x = 1 < 2;</script>',
  ].join("");
  const urls = [
    "https://example.com/path/to/page?query=1&sort=asc#frag",
    "http://localhost:8787/api/v1/items",
    "https://sub.domain.test/",
    "https://example.com/a/b/c?x=y",
    "ftp://example.com/file",
    "https://example.com/search?q=hello+world#top",
    "not a url",
  ];
  const emails = [
    "alice@example.com",
    "bob.smith+tag@sub.example.co.uk",
    "bad@@example.com",
    "carol@localhost",
    "dave_1@test.io",
    "eve@a.b",
  ];
  const semvers = [
    "1.2.3",
    "0.0.1-alpha.1",
    "2.14.0+build.2026",
    "1.2",
    "10.20.30-rc.1+sha.abc",
    "01.2.3",
  ];
  const logs = [];
  for (let i = 0; i < 24; i++) {
    const level = i % 3 === 0 ? "ERROR" : i % 3 === 1 ? "WARN" : "INFO";
    const month = 1 + (i % 12);
    const day = 1 + ((i * 7) % 28);
    const hour = (i * 5) % 24;
    const min = (i * 11) % 60;
    const sec = (i * 13) % 60;
    logs.push(
      "2026-" +
        (month < 10 ? "0" + month : "" + month) +
        "-" +
        (day < 10 ? "0" + day : "" + day) +
        "T" +
        (hour < 10 ? "0" + hour : "" + hour) +
        ":" +
        (min < 10 ? "0" + min : "" + min) +
        ":" +
        (sec < 10 ? "0" + sec : "" + sec) +
        "." +
        (100 + i * 37) +
        " " +
        level +
        " [worker-" +
        (i % 5) +
        "] request id=" +
        (1000 + i * 13) +
        " took " +
        (i * 7 + 3) +
        "ms",
    );
  }
  const pairs = [];
  const words = ["alpha", "beta", "gamma", "delta", "eps", "zeta", "eta", "theta"];
  for (let i = 0; i < 80; i++) {
    const w = words[(i * 5) % words.length];
    pairs.push(i % 2 === 0 ? w + "-" + w : w + "-" + words[(i * 3 + 1) % words.length]);
  }
  const pairText = pairs.join(" ");
  const unicodeText = "caf\\u00e9 na\\u00efve \\u65e5\\u672c\\u8a9e \\uD83D\\uDE00 \\u043f\\u0440\\u0438\\u0432\\u0435\\u0442 ok";
  const tagRe = new RegExp("<(/?)([a-zA-Z][a-zA-Z0-9]*)([^>]*)>", "g");
  const attrRe = new RegExp("([a-zA-Z-]+)\\\\s*=\\\\s*(?:\\"([^\\"]*)\\"|'([^']*)'|([^\\\\s>]+))", "g");
  const urlRe = new RegExp("^(https?)://([^/\\\\s]+)(/[^\\\\s?#]*)?(\\\\?[^\\\\s#]*)?(#\\\\S*)?$");
  const emailRe = new RegExp("^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\\\\.[A-Za-z]{2,}$");
  const semverRe = new RegExp("^(0|[1-9]\\\\d*)\\\\.(0|[1-9]\\\\d*)\\\\.(0|[1-9]\\\\d*)(?:-([0-9A-Za-z.-]+))?(?:\\\\+([0-9A-Za-z.-]+))?$");
  const logRe = new RegExp("^(\\\\d{4})-(\\\\d{2})-(\\\\d{2})[T ](\\\\d{2}):(\\\\d{2}):(\\\\d{2})(?:\\\\.(\\\\d{1,6}))?\\\\s+(INFO|WARN|ERROR)\\\\s+\\\\[([^\\\\]]+)\\\\]\\\\s+(.*)$");
  const backrefRe = new RegExp("([a-z]+)-\\\\1", "g");
  const wordRe = new RegExp("[a-z]+", "gi");
  const nonAsciiRe = new RegExp("[\\\\u0080-\\\\uffff]", "g");
  const protoRe = new RegExp("https?://");
  const wsRe = new RegExp("\\\\s+");
  const digitsRe = new RegExp("\\\\d+", "g");
  const errorLineRe = new RegExp("^ERROR.*$", "gm");
  const wordBackrefRe = new RegExp("(\\\\w+)-\\\\1", "g");
  const digitCaptureRe = new RegExp("(\\\\d+)");
  const csvSepRe = new RegExp("\\\\s*,\\\\s*");
  const nonWsRe = new RegExp("[^\\\\s]+", "g");
  for (let round = 0; round < 3; round++) {
    let tags = 0;
    let attrs = 0;
    let attrLen = 0;
    let m;
    tagRe.lastIndex = 0;
    while ((m = tagRe.exec(html)) !== null) {
      tags++;
      if (m[1] === "/") tags += 3;
      attrLen += m[2].length;
      attrRe.lastIndex = 0;
      let a;
      while ((a = attrRe.exec(m[3])) !== null) {
        attrs++;
        attrLen += a[1].length + (a[2] || a[3] || a[4] || "").length;
      }
    }
    mix(tags * 11 + attrs * 7 + attrLen);
    let urlScore = 0;
    for (let i = 0; i < urls.length; i++) {
      const match = urlRe.exec(urls[i]);
      if (match === null) {
        urlScore = (urlScore + 5) | 0;
      } else {
        urlScore = (urlScore + match[1].length * 2 + match[2].length + (match[3] || "").length) | 0;
        urlScore = (urlScore + (match[4] || "").length + (match[5] || "").length + round) | 0;
      }
      if (urls[i].replace(protoRe, "").length > 10) urlScore = (urlScore + 1) | 0;
    }
    mix(urlScore);
    let emailScore = 0;
    for (let i = 0; i < emails.length; i++) {
      if (emailRe.test(emails[i])) emailScore = (emailScore + emails[i].length) | 0;
      else emailScore = (emailScore + 1) | 0;
      const parts = emails[i].split("@");
      emailScore = (emailScore + parts.length) | 0;
    }
    mix(emailScore);
    let semverScore = 0;
    for (let i = 0; i < semvers.length; i++) {
      const match = semverRe.exec(semvers[i]);
      if (match === null) {
        semverScore = (semverScore + 3) | 0;
      } else {
        const major = Number(match[1]);
        const minor = Number(match[2]);
        const patch = Number(match[3]);
        semverScore = (semverScore + major * 100 + minor * 10 + patch) | 0;
        semverScore = (semverScore + (match[4] || "").length + (match[5] || "").length) | 0;
      }
    }
    mix(semverScore);
    let logScore = 0;
    let levelMask = 0;
    for (let i = 0; i < logs.length; i++) {
      const match = logRe.exec(logs[i]);
      if (match === null) {
        logScore = (logScore + 1) | 0;
        continue;
      }
      const level = match[8];
      const lvl = level === "ERROR" ? 4 : level === "WARN" ? 2 : 1;
      levelMask = (levelMask | lvl) & 7;
      const words = match[10].split(wsRe);
      logScore = (logScore + Number(match[2]) + Number(match[3]) + Number(match[4])) | 0;
      logScore = (logScore + words.length + match[9].length + lvl * 3) | 0;
      const cleaned = match[10].replace(digitsRe, function (d) {
        return String(Number(d) + round);
      });
      logScore = (logScore + cleaned.length) | 0;
    }
    mix(logScore * 17 + levelMask);
    const multi = logs.join("\\n");
    const errors = multi.match(errorLineRe);
    mix(errors === null ? 0 : errors.length * 19);
    const allWords = multi.match(wordRe);
    mix(allWords === null ? 0 : allWords.length);
    let backScore = 0;
    backrefRe.lastIndex = 0;
    let bm;
    while ((bm = backrefRe.exec(pairText)) !== null) {
      backScore = (backScore + bm[1].length + bm.index) | 0;
    }
    const replaced = pairText.replace(wordBackrefRe, function (whole, w) {
      return w.toUpperCase() + ":" + (w.length + round);
    });
    mix(backScore + replaced.length);
    const splitParts = logs[round].split(digitCaptureRe);
    mix(splitParts.length * 3);
    const csv = " a, b ,c,  d , e ";
    const cells = csv.split(csvSepRe);
    mix(cells.length + cells[2].length);
    const uniWords = unicodeText.match(nonWsRe);
    let uniSum = 0;
    if (uniWords !== null) {
      for (let i = 0; i < uniWords.length; i++) {
        uniSum = (uniSum + uniWords[i].length) | 0;
        for (let j = 0; j < uniWords[i].length; j++) {
          uniSum = (uniSum * 3 + uniWords[i].charCodeAt(j)) | 0;
        }
      }
    }
    const nonAscii = unicodeText.match(nonAsciiRe);
    let codePoints = 0;
    for (const ch of unicodeText) {
      codePoints++;
      if (ch.length === 2) uniSum = (uniSum + 1000) | 0;
    }
    mix(uniSum + codePoints + (nonAscii === null ? 0 : nonAscii.length));
    const replacedUni = unicodeText.replace(nonWsRe, function (w) {
      return w.length > 4 ? w.slice(0, 2) : w;
    });
    mix(replacedUni.length);
  }
  return checksum | 0;
})()
`;

const mapsetSource = `
(function () {
  let checksum = 0;
  function mix(x) {
    checksum = (Math.imul(checksum, 33) + (x | 0)) | 0;
  }
  for (let round = 0; round < 4; round++) {
    const map = new Map();
    const objKeys = [];
    for (let i = 0; i < 24; i++) objKeys.push({ id: i, tag: "k" + i });
    for (let i = 0; i < 120; i++) {
      map.set(i, i * 3 + round);
      map.set("s" + (i & 31), (i * 7 + round) & 1023);
      map.set(objKeys[i % objKeys.length], i + round);
    }
    for (let i = 0; i < 60; i++) map.set(i & 15, (i * 11) & 1023);
    let sum = 0;
    for (let i = 0; i < 120; i++) {
      if (map.has(i)) sum = (sum + map.get(i)) | 0;
      const sk = "s" + (i & 31);
      if (map.has(sk)) sum = (sum + map.get(sk)) | 0;
      if (i % 5 === 0) map.delete(i);
    }
    for (let i = 0; i < objKeys.length; i++) {
      if (map.has(objKeys[i])) sum = (sum + map.get(objKeys[i])) | 0;
    }
    mix(sum);
    let count = 0;
    for (const [k, v] of map) {
      count++;
      if (typeof k === "number") sum = (sum + k + v) | 0;
      else if (typeof k === "string") sum = (sum + k.charCodeAt(0) + v) | 0;
      else sum = (sum + k.id + v) | 0;
    }
    mix(count);
    mix(sum);
    let keySum = 0;
    for (const k of map.keys()) keySum = (keySum + (typeof k === "number" ? k : 1)) | 0;
    let valueSum = 0;
    for (const v of map.values()) valueSum = (valueSum + v) | 0;
    let fsum = 0;
    map.forEach(function (v, k) {
      fsum = (fsum + (typeof k === "number" ? k : 1) + v) | 0;
    });
    mix(keySum + valueSum + fsum);
    for (let i = 0; i < 32; i++) map.delete("s" + i);
    mix(map.size);
    const setA = new Set();
    const setB = new Set();
    for (let i = 0; i < 64; i++) {
      setA.add(i);
      setB.add((i * 3) & 63);
      setA.add("x" + (i & 15));
      setB.add("x" + ((i * 5) & 15));
    }
    for (let i = 0; i < 64; i += 2) setA.delete(i);
    let inter = 0;
    let union = 0;
    let diff = 0;
    for (const v of setA) {
      union++;
      if (setB.has(v)) inter++;
      else diff++;
    }
    for (const v of setB) if (!setA.has(v)) union++;
    const setC = new Set(setA);
    for (const v of setB) setC.add(v);
    let keys = 0;
    for (const v of setC.keys()) keys = (keys + (typeof v === "number" ? v : v.charCodeAt(1))) | 0;
    for (const v of setC.values()) if (typeof v === "string") keys = (keys + v.length) | 0;
    for (const pair of setC.entries()) if (pair[0] !== pair[1]) keys = (keys + 1) | 0;
    mix(union);
    mix(inter);
    mix(diff);
    mix(setC.size);
    mix(keys);
    const special = new Map();
    special.set(-0, "zero");
    special.set(NaN, "nan");
    special.set(0, "poszero");
    mix(special.get(0) === "poszero" ? 1 : 0);
    mix(special.get(NaN) === "nan" ? 1 : 0);
    mix(special.size);
    const arrKeys = new Set();
    arrKeys.add([1, 2]);
    arrKeys.add([1, 2]);
    const same = [3, 4];
    arrKeys.add(same);
    arrKeys.add(same);
    mix(arrKeys.size);
    mix(arrKeys.has(same) ? 1 : 0);
    arrKeys.delete(same);
    mix(arrKeys.size);
  }
  return checksum | 0;
})()
`;

const proxySource = `
(function () {
  let checksum = 0;
  const depsMap = new Map();
  const proxyCache = new Map();
  const effectStack = [];
  function track(target, key) {
    if (effectStack.length === 0) return;
    const eff = effectStack[effectStack.length - 1];
    let deps = depsMap.get(target);
    if (deps === undefined) {
      deps = new Map();
      depsMap.set(target, deps);
    }
    let bucket = deps.get(key);
    if (bucket === undefined) {
      bucket = new Set();
      deps.set(key, bucket);
    }
    bucket.add(eff);
  }
  function trigger(target, key, kind) {
    const deps = depsMap.get(target);
    if (deps === undefined) return;
    if (key === "*") {
      for (const entry of deps) {
        const effects = Array.from(entry[1]);
        for (let i = 0; i < effects.length; i++) effects[i](kind);
      }
      return;
    }
    const bucket = deps.get(key);
    if (bucket === undefined) return;
    const effects = Array.from(bucket);
    for (let i = 0; i < effects.length; i++) effects[i](kind);
  }
  function reactive(raw) {
    const cached = proxyCache.get(raw);
    if (cached !== undefined) return cached;
    const proxy = new Proxy(raw, {
      get(target, key, receiver) {
        const value = Reflect.get(target, key, receiver);
        if (typeof key !== "symbol") track(target, key);
        if (value !== null && typeof value === "object") return reactive(value);
        return value;
      },
      set(target, key, value, receiver) {
        const had = Reflect.has(target, key);
        const old = Reflect.get(target, key, receiver);
        const ok = Reflect.set(target, key, value, receiver);
        if (!had) trigger(target, "*", "add");
        if (old !== value) trigger(target, key, "set");
        return ok;
      },
      has(target, key) {
        track(target, key);
        return Reflect.has(target, key);
      },
      ownKeys(target) {
        track(target, "*");
        return Reflect.ownKeys(target);
      },
      deleteProperty(target, key) {
        const ok = Reflect.deleteProperty(target, key);
        if (ok) {
          trigger(target, key, "delete");
          trigger(target, "*", "delete");
        }
        return ok;
      },
      getOwnPropertyDescriptor(target, key) {
        track(target, key);
        return Reflect.getOwnPropertyDescriptor(target, key);
      },
      defineProperty(target, key, descriptor) {
        const ok = Reflect.defineProperty(target, key, descriptor);
        if (ok) {
          trigger(target, key, "define");
          trigger(target, "*", "define");
        }
        return ok;
      },
    });
    proxyCache.set(raw, proxy);
    return proxy;
  }
  const state = reactive({
    count: 0,
    name: "init",
    items: { a: 1, b: 2, c: 3 },
    meta: { active: true, score: 10 },
  });
  let totalRuns = 0;
  let keyRuns = 0;
  let lastTotal = 0;
  let lastKeys = 0;
  function renderTotal() {
    totalRuns++;
    lastTotal = (state.items.total + state.count) | 0;
    checksum = (checksum + lastTotal + state.name.length) | 0;
  }
  function renderKeys() {
    keyRuns++;
    let n = 0;
    for (const k in state.items) n += k.length;
    lastKeys = n + ("a" in state.items ? 1 : 0) + ("zz" in state.items ? 10 : 0);
    checksum = (checksum + lastKeys) | 0;
  }
  function runEffect(fn) {
    effectStack.push(fn);
    fn();
    effectStack.pop();
  }
  Object.defineProperty(state.items, "total", {
    get() {
      return this.a + this.b + this.c;
    },
    enumerable: true,
    configurable: true,
  });
  runEffect(renderTotal);
  runEffect(renderKeys);
  for (let i = 0; i < 8; i++) {
    state.count = (state.count + 1) | 0;
    state.items.a = (state.items.a + 2) | 0;
    if (i % 3 === 0) state.name = "n" + i;
    if (i % 4 === 0) state.items["k" + (i & 3)] = i;
    if (i % 5 === 0) delete state.items["k" + ((i + 1) & 3)];
    if (i % 7 === 0) {
      Object.defineProperty(state.meta, "doubled", {
        get() {
          return state.count * 2;
        },
        enumerable: true,
        configurable: true,
      });
      checksum = (checksum + state.meta.doubled) | 0;
    }
    state.meta.score = (state.meta.score + state.count) | 0;
    if ("score" in state.meta) checksum = (checksum + 1) | 0;
    if (state.meta.active) checksum = (checksum + 2) | 0;
    const mode = i % 3;
    if (mode === 0) {
      const keys = Object.keys(state.items);
      checksum = (checksum + keys.length * 3) | 0;
    } else if (mode === 1) {
      const entries = Object.entries(state.meta);
      checksum = (checksum + entries.length) | 0;
    } else {
      const values = Object.values(state.items);
      checksum = (checksum + values.length) | 0;
    }
    checksum = (checksum + (Reflect.get(state, "count") | 0)) | 0;
    checksum = (checksum + (Reflect.has(state.meta, "active") ? 1 : 0)) | 0;
    if (i % 9 === 0) {
      const snapshot = Object.assign({}, state.items);
      checksum = (checksum + Object.keys(snapshot).length) | 0;
    }
  }
  checksum = (checksum + totalRuns * 7 + keyRuns * 11 + lastTotal + lastKeys) | 0;
  return checksum | 0;
})()
`;

const dictSource = `
(function () {
  let checksum = 0;
  function mix(x) {
    checksum = (Math.imul(checksum, 31) + (x | 0)) | 0;
  }
  const shapes = [];
  for (let s = 0; s < 20; s++) {
    const o = {};
    for (let i = 0; i < 4 + s; i++) o["p" + ((i * 7 + s) % 16)] = i + s;
    shapes.push(o);
  }
  const keys = [];
  for (let i = 0; i < 32; i++) keys.push("p" + i);
  function readDyn(obj, key) {
    return obj[key];
  }
  function writeDyn(obj, key, value) {
    obj[key] = value;
    return value;
  }
  function hasDyn(obj, key) {
    return key in obj;
  }
  function callHasOwn(obj, key) {
    return Object.prototype.hasOwnProperty.call(obj, key);
  }
  for (let round = 0; round < 6; round++) {
    let sum = 0;
    for (let i = 0; i < shapes.length; i++) {
      const obj = shapes[i];
      const k = keys[(i * 5 + round) % keys.length];
      const v = readDyn(obj, k);
      if (v !== undefined) sum = (sum + v) | 0;
      writeDyn(obj, keys[(i * 3 + round) % keys.length], (i * 17 + round) & 255);
      if (hasDyn(obj, k)) sum = (sum + 1) | 0;
      if (callHasOwn(obj, k)) sum = (sum + 2) | 0;
      let n = 0;
      for (const prop in obj) {
        n++;
        sum = (sum + prop.charCodeAt(1) + (obj[prop] | 0)) & 0x3fffffff;
      }
      mix(n);
      const ks = Object.keys(obj);
      const vs = Object.values(obj);
      const es = Object.entries(obj);
      sum = (sum + ks.length * 3 + vs.length * 5 + es.length * 7) | 0;
      for (let j = 0; j < es.length; j++) {
        sum = (sum + es[j][0].charCodeAt(1) + (es[j][1] | 0)) & 0x3fffffff;
      }
      if (i % 2 === 0) {
        delete obj[k];
        if (!callHasOwn(obj, k)) sum = (sum + 1) | 0;
        obj[k] = (round * 9 + i) & 255;
      }
      Object.defineProperty(obj, "d" + (round & 3), {
        value: i + round,
        enumerable: true,
        writable: true,
        configurable: true,
      });
      sum = (sum + (obj["d" + (round & 3)] | 0)) | 0;
    }
    mix(sum);
    const bag = {};
    for (let i = 0; i < 64; i++) {
      const key = "x" + (i % 24);
      bag[key] = (bag[key] | 0) + i;
      if (i % 9 === 0) delete bag[key];
    }
    const bagKeys = Object.keys(bag);
    for (let i = 0; i < bagKeys.length; i++) sum = (sum + bag[bagKeys[i]]) | 0;
    mix(bagKeys.length);
    mix(sum);
    const proto = {};
    for (let i = 0; i < 16; i++) proto["g" + i] = i * 2 + round;
    const child = Object.create(proto);
    child.own = round + 1;
    for (let i = 0; i < 16; i++) {
      const key = "g" + i;
      if (key in child) sum = (sum + child[key]) | 0;
    }
    mix(Object.keys(child).length);
    mix(sum);
  }
  return checksum | 0;
})()
`;

const binarySource = `
(function () {
  const CRC_TABLE = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    CRC_TABLE[n] = c >>> 0;
  }
  function crc32(bytes, start, end) {
    let crc = 0xffffffff;
    for (let i = start; i < end; i++) crc = CRC_TABLE[(crc ^ bytes[i]) & 0xff] ^ (crc >>> 8);
    return (crc ^ 0xffffffff) >>> 0;
  }
  function writeVarint(bytes, offset, value) {
    let v = value >>> 0;
    while (v >= 0x80) {
      bytes[offset++] = (v & 0x7f) | 0x80;
      v >>>= 7;
    }
    bytes[offset++] = v;
    return offset;
  }
  function readVarint(bytes, state) {
    let v = 0;
    let shift = 0;
    while (true) {
      const b = bytes[state.offset++];
      v |= (b & 0x7f) << shift;
      if ((b & 0x80) === 0) break;
      shift += 7;
    }
    return v >>> 0;
  }
  function utf8Encode(str, out, offset) {
    for (let i = 0; i < str.length; i++) {
      let code = str.charCodeAt(i);
      if (code >= 0xd800 && code <= 0xdbff && i + 1 < str.length) {
        const next = str.charCodeAt(i + 1);
        if (next >= 0xdc00 && next <= 0xdfff) {
          code = 0x10000 + ((code - 0xd800) << 10) + (next - 0xdc00);
          i++;
        }
      }
      if (code < 0x80) {
        out[offset++] = code;
      } else if (code < 0x800) {
        out[offset++] = 0xc0 | (code >> 6);
        out[offset++] = 0x80 | (code & 0x3f);
      } else if (code < 0x10000) {
        out[offset++] = 0xe0 | (code >> 12);
        out[offset++] = 0x80 | ((code >> 6) & 0x3f);
        out[offset++] = 0x80 | (code & 0x3f);
      } else {
        out[offset++] = 0xf0 | (code >> 18);
        out[offset++] = 0x80 | ((code >> 12) & 0x3f);
        out[offset++] = 0x80 | ((code >> 6) & 0x3f);
        out[offset++] = 0x80 | (code & 0x3f);
      }
    }
    return offset;
  }
  function utf8Decode(bytes, start, end) {
    let s = "";
    let i = start;
    while (i < end) {
      const b = bytes[i++];
      let code;
      if (b < 0x80) {
        code = b;
      } else if (b < 0xe0) {
        code = ((b & 0x1f) << 6) | (bytes[i++] & 0x3f);
      } else if (b < 0xf0) {
        code = ((b & 0x0f) << 12) | ((bytes[i++] & 0x3f) << 6) | (bytes[i++] & 0x3f);
      } else {
        code =
          ((b & 0x07) << 18) |
          ((bytes[i++] & 0x3f) << 12) |
          ((bytes[i++] & 0x3f) << 6) |
          (bytes[i++] & 0x3f);
      }
      if (code >= 0x10000) {
        code -= 0x10000;
        s += String.fromCharCode(0xd800 + (code >> 10), 0xdc00 + (code & 0x3ff));
      } else {
        s += String.fromCharCode(code);
      }
    }
    return s;
  }
  const SIZE = 2048;
  const src = new Uint8Array(SIZE);
  let seed = 0x13579bdf;
  for (let i = 0; i < SIZE; i++) {
    seed = (Math.imul(seed, 1103515245) + 12345) | 0;
    src[i] = i % 7 === 0 ? (seed >>> 24) & 0x7f : i % 64;
  }
  for (let i = 0; i < 96; i++) {
    const off = (i * 19) % (SIZE - 16);
    for (let j = 0; j < 16; j++) src[off + j] = src[((i * 7) % 32) + j];
  }
  const encoded = new Uint8Array(SIZE * 2 + 64);
  const table = new Int32Array(256);
  for (let i = 0; i < 256; i++) table[i] = -1;
  let outPos = writeVarint(encoded, 0, SIZE);
  let i = 0;
  let matchCount = 0;
  let literalCount = 0;
  while (i < SIZE) {
    let bestLen = 0;
    let bestDist = 0;
    if (i + 3 <= SIZE) {
      const h = ((src[i] << 4) ^ (src[i + 1] << 2) ^ src[i + 2]) & 0xff;
      const prev = table[h];
      table[h] = i;
      if (prev >= 0) {
        let maxLen = SIZE - i;
        if (maxLen > 18) maxLen = 18;
        let len = 0;
        while (len < maxLen && src[prev + len] === src[i + len]) len++;
        if (len >= 3) {
          bestLen = len;
          bestDist = i - prev;
        }
      }
    }
    if (bestLen >= 3) {
      encoded[outPos++] = 0x80 | (bestLen - 3);
      outPos = writeVarint(encoded, outPos, bestDist);
      for (let k = 1; k < bestLen; k++) {
        if (i + k + 3 <= SIZE) {
          const h = ((src[i + k] << 4) ^ (src[i + k + 1] << 2) ^ src[i + k + 2]) & 0xff;
          table[h] = i + k;
        }
      }
      i += bestLen;
      matchCount++;
    } else {
      encoded[outPos++] = src[i];
      i++;
      literalCount++;
    }
  }
  const decoded = new Uint8Array(SIZE);
  const state = { offset: 0 };
  const origLen = readVarint(encoded, state);
  let decPos = 0;
  while (decPos < origLen) {
    const b = encoded[state.offset++];
    if (b & 0x80) {
      const len = (b & 0x7f) + 3;
      const dist = readVarint(encoded, state);
      for (let k = 0; k < len; k++) decoded[decPos + k] = decoded[decPos - dist + k];
      decPos += len;
    } else {
      decoded[decPos++] = b;
    }
  }
  let mismatch = 0;
  for (let j = 0; j < SIZE; j++) if (src[j] !== decoded[j]) mismatch++;
  const dvBuf = new ArrayBuffer(256);
  const view = new DataView(dvBuf);
  const words = new Int32Array(dvBuf, 0, 64);
  for (let j = 0; j < 64; j++) view.setInt32(j * 4, Math.imul(j, 2654435761) | 0, true);
  let wsum = 0;
  for (let j = 0; j < 64; j++) {
    const w = view.getInt32(j * 4, true);
    words[j] = (w ^ (w >>> 13)) | 0;
  }
  for (let j = 0; j < 64; j++) wsum = (wsum + words[j]) | 0;
  const text =
    "hello world caf\\u00e9 \\u65e5\\u672c\\u8a9e \\uD83D\\uDE00 end " + (matchCount + literalCount);
  const utf8 = new Uint8Array(512);
  const utf8Len = utf8Encode(text, utf8, 0);
  const roundTrip = utf8Decode(utf8, 0, utf8Len);
  let textSum = 0;
  for (let j = 0; j < roundTrip.length; j++) {
    textSum = (Math.imul(textSum, 31) + roundTrip.charCodeAt(j)) | 0;
  }
  const crc = crc32(decoded, 0, SIZE);
  let acc = 0x123456789abcdefn;
  for (let j = 0; j < SIZE; j += 37) {
    acc = (acc * 1099511628211n + BigInt(decoded[j]) + BigInt(crc)) & 0xffffffffffffffffn;
  }
  const low = Number(acc & 0xffffffffn) | 0;
  const checksum =
    ((crc | 0) ^ (wsum | 0) ^ (textSum | 0) ^ low ^ mismatch) +
    matchCount * 3 +
    literalCount * 5 +
    origLen;
  return checksum | 0;
})()
`;

const sortSource = `
(function () {
  let checksum = 0;
  function mix(x) {
    checksum = (Math.imul(checksum, 31) + (x | 0)) | 0;
  }
  function compareNum(a, b) {
    return a - b;
  }
  function compareObj(a, b) {
    if (a.k !== b.k) return a.k < b.k ? -1 : 1;
    return a.id - b.id;
  }
  function compareStr(a, b) {
    return a < b ? -1 : a > b ? 1 : 0;
  }
  const base = [];
  for (let i = 0; i < 160; i++) base.push(((i * 73 + 19) % 97) - 48);
  const objs = [];
  for (let i = 0; i < 90; i++) {
    objs.push({ k: (i * 37) % 11, id: i, tag: "t" + ((i * 13) % 17) });
  }
  const words = [];
  for (let i = 0; i < 80; i++) words.push("w" + ((i * 29) % 53) + "-" + (i % 7));
  function destructure([a = 1, b = 5, ...rest], { x, ...other } = {}) {
    let total = a + b + rest.length;
    for (let i = 0; i < rest.length; i++) total += rest[i];
    for (const k in other) total += other[k];
    if (x !== undefined) total += x;
    return total | 0;
  }
  function* range(start, step, count) {
    let v = start;
    for (let i = 0; i < count; i++) {
      yield v;
      v += step;
    }
    return v;
  }
  function* flatten(items) {
    for (let i = 0; i < items.length; i++) {
      if (Array.isArray(items[i])) yield* flatten(items[i]);
      else yield items[i];
    }
  }
  function* pipeline(source) {
    for (const value of source) {
      const doubled = yield value * 2;
      yield (doubled || 0) + 1;
    }
  }
  for (let round = 0; round < 4; round++) {
    const nums = base.slice();
    nums.sort(compareNum);
    mix(nums[0] * 7 + nums[nums.length - 1] + nums[(round * 17) % nums.length]);
    const ws = words.slice(0, 40 + round * 5);
    ws.sort(compareStr);
    mix(ws[0].length + ws[ws.length - 1].charCodeAt(1));
    const os = objs.slice();
    os.sort(compareObj);
    let osSum = 0;
    for (let i = 0; i < os.length; i += 9) osSum = (osSum + os[i].k * 3 + os[i].id) | 0;
    mix(osSum);
    const rev = base.slice(0, 60);
    rev.sort(function (a, b) {
      return b - a;
    });
    mix(rev[0] + rev[rev.length - 1]);
    const sp = base.slice();
    sp.splice(10, 5, 999, 888, 777);
    sp.splice(3, 0, 111, 222);
    sp.splice(sp.length - 4, 2);
    let spSum = 0;
    for (let i = 0; i < sp.length; i += 7) spSum = (spSum + sp[i] + i) | 0;
    mix(spSum);
    const sliced = sp.slice(2, 42);
    const mapped = sliced.flatMap(function (v, i) {
      return i & 1 ? [v, v * 2] : [v + i];
    });
    const joined = mapped.slice(0, 24).join(",");
    mix(mapped.length * 13 + joined.length + joined.charCodeAt(3));
    const arr = [round + 1, round + 2, 3, 4, 5];
    const obj = {
      x: round,
      y: { z: round + 3, p: 4, q: 5 },
      m: 6,
      n: 7,
    };
    mix(destructure(arr, { x: round, m: 4, n: 5 }));
    mix(destructure([round], {}));
    mix(destructure([], { x: 2 }));
    const [first = 10, second = 20, ...tail] = round % 2 === 0 ? [round] : [round, 9, 8, 7];
    const nestedObj = round % 2 === 0 ? { x: round } : obj;
    const { x: px = 1, y: { z: pz = 2 } = {} } = nestedObj;
    const flat = { m: 6, n: 7, o: round + 8 };
    const { m: pm = 0, ...restObj } = flat;
    let dsum = first + second + tail.length + px + pz + pm;
    for (const k in restObj) dsum += restObj[k] | 0;
    mix(dsum);
    let gsum = 0;
    for (const v of range(round, 3, 12)) gsum = (gsum + v) | 0;
    const nested = [1, [2, [3, 4], 5], [[6], 7, 8]];
    for (const v of flatten(nested)) gsum = (Math.imul(gsum, 3) + v + round) | 0;
    const gen = pipeline(range(1, 2, 6));
    let step = gen.next();
    let sent = 0;
    while (!step.done) {
      gsum = (gsum + step.value) | 0;
      step = gen.next((sent++ & 3) + round);
    }
    gsum = (gsum + (step.value | 0)) | 0;
    mix(gsum);
  }
  return checksum | 0;
})()
`;

const classTrySource = `
(function () {
  let checksum = 0;
  let throwCount = 0;
  let finallyCount = 0;
  class Node {
    #kind;
    #value;
    constructor(kind, value) {
      this.#kind = kind;
      this.#value = value;
    }
    get kind() {
      return this.#kind;
    }
    get value() {
      return this.#value;
    }
    set value(v) {
      this.#value = v | 0;
    }
    describe(prefix) {
      return prefix + ":" + this.#kind + "=" + this.#value;
    }
    evaluate() {
      return this.#value;
    }
  }
  class Expr extends Node {
    static created = 0;
    #tag;
    constructor(kind, value, tag) {
      super(kind, value);
      this.#tag = tag;
      Expr.created++;
    }
    get tag() {
      return this.#tag;
    }
    describe(prefix) {
      return super.describe(prefix) + "/" + this.#tag;
    }
    evaluate() {
      return super.evaluate() * 2;
    }
  }
  class BinOp extends Expr {
    static created = 0;
    #left;
    #right;
    constructor(kind, tag, left, right) {
      super(kind, 0, tag);
      this.#left = left;
      this.#right = right;
      BinOp.created++;
    }
    get left() {
      return this.#left;
    }
    get right() {
      return this.#right;
    }
    describe(prefix) {
      return super.describe(prefix) + "(" + this.#left.describe("l") + "," + this.#right.describe("r") + ")";
    }
    evaluate() {
      const l = this.#left.evaluate();
      const r = this.#right.evaluate();
      switch (this.kind) {
        case "add":
          return (l + r) | 0;
        case "sub":
          return (l - r) | 0;
        case "mul":
          return Math.imul(l, r);
        case "div":
          if (r === 0) throw new RangeError("division by zero");
          return (l / r) | 0;
        default:
          throw new Error("unknown op " + this.kind);
      }
    }
  }
  class AddOp extends BinOp {
    constructor(left, right) {
      super("add", "add", left, right);
    }
    evaluate() {
      return (super.evaluate() + 1) | 0;
    }
  }
  class MulOp extends BinOp {
    constructor(left, right) {
      super("mul", "mul", left, right);
    }
  }
  class DivOp extends BinOp {
    constructor(left, right) {
      super("div", "div", left, right);
    }
  }
  function buildProgram() {
    const OP = {
      PUSH: 0,
      LOAD: 1,
      STORE: 2,
      ADD: 3,
      SUB: 4,
      MUL: 5,
      DUP: 6,
      JMP: 7,
      JNZ: 8,
      DIV: 9,
      THROW: 10,
      HALT: 11,
    };
    const code = [];
    const emit = function (op, arg) {
      code.push(op);
      if (arg !== undefined) code.push(arg);
    };
    emit(OP.PUSH, 0);
    emit(OP.STORE, 1);
    emit(OP.PUSH, 1);
    emit(OP.STORE, 2);
    const loop = code.length;
    emit(OP.LOAD, 2);
    emit(OP.LOAD, 0);
    emit(OP.SUB);
    const jnzPos = code.length + 1;
    emit(OP.JNZ, 0);
    const doneJmp = code.length + 1;
    emit(OP.JMP, 0);
    const body = code.length;
    code[jnzPos] = body;
    emit(OP.LOAD, 1);
    emit(OP.LOAD, 2);
    emit(OP.LOAD, 2);
    emit(OP.MUL);
    emit(OP.ADD);
    emit(OP.STORE, 1);
    emit(OP.LOAD, 2);
    emit(OP.PUSH, 1);
    emit(OP.ADD);
    emit(OP.STORE, 2);
    emit(OP.JMP, loop);
    const done = code.length;
    code[doneJmp] = done;
    emit(OP.LOAD, 1);
    emit(OP.HALT);
    return { code: code, OP: OP };
  }
  function runProgram(code, opcodes, input) {
    const stack = [];
    const vars = new Int32Array(8);
    let pc = 0;
    let steps = 0;
    let out = 0;
    vars[0] = input | 0;
    while (pc < code.length && steps++ < 5000) {
      const op = code[pc++];
      try {
        switch (op) {
          case opcodes.PUSH:
            stack.push(code[pc++]);
            break;
          case opcodes.LOAD:
            stack.push(vars[code[pc++]]);
            break;
          case opcodes.STORE:
            vars[code[pc++]] = stack.pop() | 0;
            break;
          case opcodes.ADD: {
            const b = stack.pop();
            const a = stack.pop();
            stack.push((a + b) | 0);
            break;
          }
          case opcodes.SUB: {
            const b = stack.pop();
            const a = stack.pop();
            stack.push((a - b) | 0);
            break;
          }
          case opcodes.MUL: {
            const b = stack.pop();
            const a = stack.pop();
            stack.push(Math.imul(a, b));
            break;
          }
          case opcodes.DIV: {
            const b = stack.pop();
            const a = stack.pop();
            if (b === 0) throw new RangeError("div0");
            stack.push((a / b) | 0);
            break;
          }
          case opcodes.DUP:
            stack.push(stack[stack.length - 1]);
            break;
          case opcodes.JMP:
            pc = code[pc];
            break;
          case opcodes.JNZ: {
            const target = code[pc++];
            const v = stack.pop();
            if (v !== 0) pc = target;
            break;
          }
          case opcodes.THROW:
            throw new Error("op-throw");
          case opcodes.HALT:
            out = stack.length > 0 ? stack[stack.length - 1] : 0;
            return out | 0;
          default:
            throw new Error("bad opcode " + op);
        }
      } catch (err) {
        throwCount++;
        stack.push(-1);
      } finally {
        finallyCount++;
      }
    }
    return out | 0;
  }
  function tryFinallyTest(x) {
    let result = 0;
    try {
      if (x < 0) throw new RangeError("neg");
      result = x * 3 + 1;
      if (x % 2 === 0) return result;
      result += 5;
    } catch (e) {
      throwCount++;
      result = -x;
    } finally {
      finallyCount++;
      checksum = (checksum + (result & 7)) | 0;
    }
    return result | 0;
  }
  function finallyReturn(x) {
    try {
      if (x > 2) return x * 2;
      throw new Error("small");
    } catch (e) {
      throwCount++;
      return x + 100;
    } finally {
      finallyCount++;
    }
  }
  const prog = buildProgram();
  for (let round = 0; round < 5; round++) {
    const input = 8 + round * 3;
    const sum = runProgram(prog.code, prog.OP, input);
    const expected = (input * (input - 1) * (2 * input - 1)) / 6;
    checksum = (Math.imul(checksum, 31) + sum + (expected | 0)) | 0;
  }
  const throwProg = [prog.OP.PUSH, 9, prog.OP.THROW, prog.OP.HALT];
  const divProg = [
    prog.OP.PUSH,
    8,
    prog.OP.PUSH,
    0,
    prog.OP.DIV,
    prog.OP.PUSH,
    5,
    prog.OP.ADD,
    prog.OP.HALT,
  ];
  for (let round = 0; round < 3; round++) {
    checksum = (checksum + runProgram(throwProg, prog.OP, round)) | 0;
    checksum = (checksum + runProgram(divProg, prog.OP, round)) | 0;
  }
  const leaves = [];
  for (let i = 0; i < 12; i++) {
    leaves.push(new Expr("num", (i * 7) % 13, "n" + i));
  }
  for (let round = 0; round < 4; round++) {
    let node = leaves[round % leaves.length];
    for (let i = 0; i < 6; i++) {
      const right = leaves[(i * 3 + round) % leaves.length];
      const kind = (i + round) % 3;
      if (kind === 0) node = new AddOp(node, right);
      else if (kind === 1) node = new MulOp(node, right);
      else node = new DivOp(node, right);
    }
    const val = node.evaluate();
    const desc = node.describe("root");
    checksum = (Math.imul(checksum, 31) + val + desc.length + (node instanceof BinOp ? 1 : 0)) | 0;
    checksum = (checksum + (node instanceof Expr ? 2 : 0) + (node instanceof Node ? 4 : 0)) | 0;
    try {
      const zero = new Expr("num", 0, "z");
      const bad = new DivOp(node, zero);
      bad.evaluate();
      checksum = (checksum + 99) | 0;
    } catch (err) {
      throwCount++;
      checksum = (checksum + (err instanceof RangeError ? 7 : 3)) | 0;
    } finally {
      finallyCount++;
    }
    checksum = (checksum + tryFinallyTest(round - 1) + finallyReturn(round)) | 0;
    node.value = round * 5;
    checksum = (checksum + node.value + node.kind.length + node.tag.length) | 0;
    checksum = (checksum + ("[" + node.kind + ":" + val + ":" + desc.length + "]").length) | 0;
  }
  checksum = (checksum + Expr.created * 3 + BinOp.created * 5 + throwCount * 7 + finallyCount * 11) | 0;
  return checksum | 0;
})()
`;

const aquariumTdlSource = `
(function () {
  function mul4(dst, a, b) {
    const a00 = a[0], a01 = a[1], a02 = a[2], a03 = a[3];
    const a10 = a[4], a11 = a[5], a12 = a[6], a13 = a[7];
    const a20 = a[8], a21 = a[9], a22 = a[10], a23 = a[11];
    const a30 = a[12], a31 = a[13], a32 = a[14], a33 = a[15];
    const b00 = b[0], b01 = b[1], b02 = b[2], b03 = b[3];
    const b10 = b[4], b11 = b[5], b12 = b[6], b13 = b[7];
    const b20 = b[8], b21 = b[9], b22 = b[10], b23 = b[11];
    const b30 = b[12], b31 = b[13], b32 = b[14], b33 = b[15];
    dst[0] = a00 * b00 + a01 * b10 + a02 * b20 + a03 * b30;
    dst[1] = a00 * b01 + a01 * b11 + a02 * b21 + a03 * b31;
    dst[2] = a00 * b02 + a01 * b12 + a02 * b22 + a03 * b32;
    dst[3] = a00 * b03 + a01 * b13 + a02 * b23 + a03 * b33;
    dst[4] = a10 * b00 + a11 * b10 + a12 * b20 + a13 * b30;
    dst[5] = a10 * b01 + a11 * b11 + a12 * b21 + a13 * b31;
    dst[6] = a10 * b02 + a11 * b12 + a12 * b22 + a13 * b32;
    dst[7] = a10 * b03 + a11 * b13 + a12 * b23 + a13 * b33;
    dst[8] = a20 * b00 + a21 * b10 + a22 * b20 + a23 * b30;
    dst[9] = a20 * b01 + a21 * b11 + a22 * b21 + a23 * b31;
    dst[10] = a20 * b02 + a21 * b12 + a22 * b22 + a23 * b32;
    dst[11] = a20 * b03 + a21 * b13 + a22 * b23 + a23 * b33;
    dst[12] = a30 * b00 + a31 * b10 + a32 * b20 + a33 * b30;
    dst[13] = a30 * b01 + a31 * b11 + a32 * b21 + a33 * b31;
    dst[14] = a30 * b02 + a31 * b12 + a32 * b22 + a33 * b32;
    dst[15] = a30 * b03 + a31 * b13 + a32 * b23 + a33 * b33;
    return dst;
  }
  function translation(dst, v) {
    const x = v[0], y = v[1], z = v[2];
    dst[0] = 1; dst[1] = 0; dst[2] = 0; dst[3] = 0;
    dst[4] = 0; dst[5] = 1; dst[6] = 0; dst[7] = 0;
    dst[8] = 0; dst[9] = 0; dst[10] = 1; dst[11] = 0;
    dst[12] = x; dst[13] = y; dst[14] = z; dst[15] = 1;
    return dst;
  }
  function scaling(dst, v) {
    const x = v[0], y = v[1], z = v[2];
    dst[0] = x; dst[1] = 0; dst[2] = 0; dst[3] = 0;
    dst[4] = 0; dst[5] = y; dst[6] = 0; dst[7] = 0;
    dst[8] = 0; dst[9] = 0; dst[10] = z; dst[11] = 0;
    dst[12] = 0; dst[13] = 0; dst[14] = 0; dst[15] = 1;
    return dst;
  }
  function rotationY(dst, angle) {
    const c = Math.cos(angle), s = Math.sin(angle);
    dst[0] = c; dst[1] = 0; dst[2] = -s; dst[3] = 0;
    dst[4] = 0; dst[5] = 1; dst[6] = 0; dst[7] = 0;
    dst[8] = s; dst[9] = 0; dst[10] = c; dst[11] = 0;
    dst[12] = 0; dst[13] = 0; dst[14] = 0; dst[15] = 1;
    return dst;
  }
  function inverse4(dst, m) {
    const m00 = m[0], m01 = m[1], m02 = m[2], m03 = m[3];
    const m10 = m[4], m11 = m[5], m12 = m[6], m13 = m[7];
    const m20 = m[8], m21 = m[9], m22 = m[10], m23 = m[11];
    const m30 = m[12], m31 = m[13], m32 = m[14], m33 = m[15];
    const n0 = m00 * m11 - m01 * m10;
    const n1 = m00 * m12 - m02 * m10;
    const n2 = m00 * m13 - m03 * m10;
    const n3 = m01 * m12 - m02 * m11;
    const n4 = m01 * m13 - m03 * m11;
    const n5 = m02 * m13 - m03 * m12;
    const n6 = m20 * m31 - m21 * m30;
    const n7 = m20 * m32 - m22 * m30;
    const n8 = m20 * m33 - m23 * m30;
    const n9 = m21 * m32 - m22 * m31;
    const n10 = m21 * m33 - m23 * m31;
    const n11 = m22 * m33 - m23 * m32;
    const det = 1.0 / (n0 * n11 - n1 * n10 + n2 * n9 + n3 * n8 - n4 * n7 + n5 * n6);
    dst[0] = (m11 * n11 - m12 * n10 + m13 * n9) * det;
    dst[1] = (m02 * n10 - m01 * n11 - m03 * n9) * det;
    dst[2] = (m31 * n5 - m32 * n4 + m33 * n3) * det;
    dst[3] = (m22 * n4 - m21 * n5 - m23 * n3) * det;
    dst[4] = (m12 * n8 - m10 * n11 - m13 * n7) * det;
    dst[5] = (m00 * n11 - m02 * n8 + m03 * n7) * det;
    dst[6] = (m32 * n2 - m30 * n5 - m33 * n1) * det;
    dst[7] = (m20 * n5 - m22 * n2 + m23 * n1) * det;
    dst[8] = (m10 * n10 - m11 * n8 + m13 * n6) * det;
    dst[9] = (m01 * n8 - m00 * n10 - m03 * n6) * det;
    dst[10] = (m30 * n4 - m31 * n2 + m33 * n0) * det;
    dst[11] = (m21 * n2 - m20 * n4 - m23 * n0) * det;
    dst[12] = (m11 * n7 - m10 * n9 - m12 * n6) * det;
    dst[13] = (m00 * n9 - m01 * n7 + m02 * n6) * det;
    dst[14] = (m31 * n1 - m30 * n3 - m32 * n0) * det;
    dst[15] = (m20 * n3 - m21 * n1 + m22 * n0) * det;
    return dst;
  }
  function transpose4(dst, m) {
    dst[0] = m[0]; dst[1] = m[4]; dst[2] = m[8]; dst[3] = m[12];
    dst[4] = m[1]; dst[5] = m[5]; dst[6] = m[9]; dst[7] = m[13];
    dst[8] = m[2]; dst[9] = m[6]; dst[10] = m[10]; dst[11] = m[14];
    dst[12] = m[3]; dst[13] = m[7]; dst[14] = m[11]; dst[15] = m[15];
    return dst;
  }
  function cameraLookAt(dst, eye, target, up) {
    let z0 = eye[0] - target[0];
    let z1 = eye[1] - target[1];
    let z2 = eye[2] - target[2];
    let len = 1 / Math.sqrt(z0 * z0 + z1 * z1 + z2 * z2);
    z0 *= len; z1 *= len; z2 *= len;
    let x0 = up[1] * z2 - up[2] * z1;
    let x1 = up[2] * z0 - up[0] * z2;
    let x2 = up[0] * z1 - up[1] * z0;
    len = Math.sqrt(x0 * x0 + x1 * x1 + x2 * x2);
    if (len !== 0) {
      len = 1 / len;
      x0 *= len; x1 *= len; x2 *= len;
    } else {
      x0 = 0; x1 = 0; x2 = 0;
    }
    let y0 = z1 * x2 - z2 * x1;
    let y1 = z2 * x0 - z0 * x2;
    let y2 = z0 * x1 - z1 * x0;
    len = Math.sqrt(y0 * y0 + y1 * y1 + y2 * y2);
    if (len !== 0) {
      len = 1 / len;
      y0 *= len; y1 *= len; y2 *= len;
    } else {
      y0 = 0; y1 = 0; y2 = 0;
    }
    dst[0] = x0; dst[1] = y0; dst[2] = z0; dst[3] = 0;
    dst[4] = x1; dst[5] = y1; dst[6] = z1; dst[7] = 0;
    dst[8] = x2; dst[9] = y2; dst[10] = z2; dst[11] = 0;
    dst[12] = -(x0 * eye[0] + x1 * eye[1] + x2 * eye[2]);
    dst[13] = -(y0 * eye[0] + y1 * eye[1] + y2 * eye[2]);
    dst[14] = -(z0 * eye[0] + z1 * eye[1] + z2 * eye[2]);
    dst[15] = 1;
    return dst;
  }
  function perspective(dst, fov, aspect, near, far) {
    const f = Math.tan(0.5 * Math.PI - 0.5 * fov);
    const rangeInv = 1.0 / (near - far);
    dst[0] = f / aspect; dst[1] = 0; dst[2] = 0; dst[3] = 0;
    dst[4] = 0; dst[5] = f; dst[6] = 0; dst[7] = 0;
    dst[8] = 0; dst[9] = 0; dst[10] = (near + far) * rangeInv; dst[11] = -1;
    dst[12] = 0; dst[13] = 0; dst[14] = near * far * rangeInv * 2; dst[15] = 0;
    return dst;
  }
  const view = new Float32Array(16);
  const proj = new Float32Array(16);
  const viewProj = new Float32Array(16);
  const world = new Float32Array(16);
  const worldViewProjection = new Float32Array(16);
  const worldInverse = new Float32Array(16);
  const worldInverseTranspose = new Float32Array(16);
  const tempT = new Float32Array(16);
  const tempR = new Float32Array(16);
  const tempS = new Float32Array(16);
  const pos = new Float32Array(3);
  const scaleV = new Float32Array(3);
  const eye = new Float32Array(3);
  const target = new Float32Array(3);
  const up = new Float32Array([0, 1, 0]);
  const fish = [];
  for (let i = 0; i < 64; i++) {
    fish.push({
      radius: 8 + (i % 11) * 1.5,
      speed: 0.4 + (i % 7) * 0.12,
      height: ((i % 9) - 4) * 1.2,
      phase: i * 0.37,
      scale: 0.6 + (i % 5) * 0.15,
    });
  }
  let checksum = 0;
  for (let frame = 0; frame < 4; frame++) {
    const t = frame * 0.16;
    eye[0] = Math.sin(t) * 28;
    eye[1] = 4 + Math.cos(t * 0.5) * 2;
    eye[2] = Math.cos(t) * 28;
    target[0] = Math.sin(t + 0.4) * 5;
    target[1] = 0;
    target[2] = Math.cos(t + 0.4) * 5;
    cameraLookAt(view, eye, target, up);
    perspective(proj, 1.0472, 16 / 9, 0.1, 500);
    mul4(viewProj, view, proj);
    for (let i = 0; i < fish.length; i++) {
      const f = fish[i];
      const ang = t * f.speed + f.phase;
      pos[0] = Math.sin(ang) * f.radius;
      pos[1] = f.height + Math.sin(ang * 2) * 0.8;
      pos[2] = Math.cos(ang) * f.radius;
      scaleV[0] = f.scale;
      scaleV[1] = f.scale;
      scaleV[2] = f.scale;
      translation(tempT, pos);
      rotationY(tempR, ang);
      scaling(tempS, scaleV);
      mul4(world, tempT, tempR);
      mul4(world, world, tempS);
      mul4(worldViewProjection, world, viewProj);
      inverse4(worldInverse, world);
      transpose4(worldInverseTranspose, worldInverse);
      checksum =
        (checksum +
          Math.round(world[0] * 1000) +
          Math.round(world[5] * 1000) +
          Math.round(world[12] * 100) +
          Math.round(world[14] * 100)) |
        0;
      checksum =
        (checksum +
          Math.round(worldViewProjection[0] * 1000) +
          Math.round(worldViewProjection[5] * 1000) +
          Math.round(worldViewProjection[15] * 1000)) |
        0;
      checksum =
        (checksum +
          Math.round(worldInverse[12] * 1000) +
          Math.round(worldInverse[14] * 1000) +
          Math.round(worldInverseTranspose[1] * 1000) +
          Math.round(worldInverseTranspose[4] * 1000)) |
        0;
    }
  }
  return checksum | 0;
})()
`;

const compile = compileSource();

export const boaCases = [
  { name: "boa.numeric", source: numericSource, expected: "12171917" },
  { name: "boa.crypto", source: cryptoSource, expected: "759605511" },
  { name: "boa.oop", source: oopSource, expected: "2227002" },
  { name: "boa.splay", source: splaySource, expected: "53827" },
  { name: "boa.spa", source: spaSource, expected: "118570" },
  { name: "boa.aquarium", source: aquariumSource, expected: "952250" },
  { name: "boa.rxjs", source: rxjsSource, expected: "363021" },
  { name: "boa.compile", source: compile, expected: "517780" },
  { name: "boa.deltablue", source: deltaBlueSource, expected: "27767" },
  { name: "boa.raytrace", source: raytraceSource, expected: "-1238481180" },
  { name: "boa.earley", source: earleySource, expected: "-1696141111" },
  { name: "boa.regexp", source: regexpSource, expected: "31387941" },
  { name: "boa.mapset", source: mapsetSource, expected: "938666532" },
  { name: "boa.proxy", source: proxySource, expected: "5846" },
  { name: "boa.dict", source: dictSource, expected: "1528031431" },
  { name: "boa.binary", source: binarySource, expected: "-1270328464" },
  { name: "boa.sort", source: sortSource, expected: "1886237854" },
  { name: "boa.class_try", source: classTrySource, expected: "433786746" },
  { name: "boa.aquarium_tdl", source: aquariumTdlSource, expected: "8003805" },
];

/** @param {unknown} b
 * @param {unknown} core
 * @param {{profile: boolean, drain: () => unknown, check: Function}} options
 * @returns {void} */
export function registerBoaCases(b, core, { profile, drain, check }) {
  if (!globalThis.__ks_state) {
    globalThis.__ks_state = {
      fetchResource() {},
      cancelResource() {},
      consoleLog() {},
    };
  }
  for (const { name, source, expected } of boaCases) {
    const run = () => {
      const result = core.ks_eval_sync(source);
      check(result === expected, `${name}: expected ${expected}, got ${result}`);
      return result;
    };
    let primed = false;
    b.run(name, run, {
      ...(profile ? { batch: 1, warmup: 0, samples: 5 } : {}),
      setup() {
        if (!primed) {
          run();
          primed = true;
        }
        if (profile) drain();
      },
      teardown() {
        if (profile) console.error("HOTPATH:" + JSON.stringify([name, drain()]));
      },
    });
  }
}

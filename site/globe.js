// The Memory globe from the roomia app, redrawn on a canvas: the same projection, grid and
// colours as app/roomia-app/src/views/globe.rs, fed with the continents of a fictional vault.
(() => {
  const canvas = document.querySelector("canvas.globe");
  if (!canvas) return;
  const SPIN = 0.37, TILT = 0.41, REST = 0.9, SAMPLES = 48;
  const ink = [195, 202, 255]; // theme text colour used for sea, grid and rim
  const rgba = (c, a) => `rgba(${c[0]},${c[1]},${c[2]},${a})`;
  const [sinT, cosT] = [Math.sin(TILT), Math.cos(TILT)];

  const project = (lat, lon, spin) => {
    const x = Math.cos(lat) * Math.sin(lon + spin);
    let y = Math.sin(lat);
    let z = Math.cos(lat) * Math.cos(lon + spin);
    [y, z] = [y * cosT - z * sinT, y * sinT + z * cosT];
    return [x, -y, z];
  };

  const rings = (land, spin) => land.r.flatMap((ring) => {
    const pts = ring.map(([lat, lon]) => project(lat, lon, spin));
    if (pts.every((p) => p[2] < 0)) return [];
    return [pts.map(([x, y, z]) => {
      if (z >= 0) return [x, y];
      const len = Math.hypot(x, y);
      return len > 1e-4 ? [x / len, y / len] : [1, 0];
    })];
  });

  const wire = (spin) => {
    const lines = [];
    const run = (samples) => {
      let cur = [];
      for (const [x, y, z] of samples) {
        if (z >= 0) cur.push([x, y]);
        else { if (cur.length > 1) lines.push(cur); cur = []; }
      }
      if (cur.length > 1) lines.push(cur);
    };
    const step = Math.PI / 6;
    for (let p = -2; p <= 2; p++) {
      run(Array.from({ length: SAMPLES + 1 }, (_, i) => project(p * step, (2 * Math.PI * i) / SAMPLES, spin)));
    }
    for (let m = 0; m < 12; m++) {
      run(Array.from({ length: SAMPLES + 1 }, (_, i) => project(-Math.PI / 2 + (Math.PI * i) / SAMPLES, m * step, spin)));
    }
    return lines;
  };

  const reduce = matchMedia("(prefers-reduced-motion: reduce)").matches;
  const ctx = canvas.getContext("2d");
  let lands = [];
  const size = () => {
    const css = canvas.clientWidth, dpr = window.devicePixelRatio || 1;
    canvas.width = canvas.height = Math.round(css * dpr);
    return [css * dpr, dpr];
  };
  const draw = (t) => {
    const [px, dpr] = size();
    const r = px / 2 - 2 * dpr, c = px / 2;
    const at = ([x, y]) => [c + x * r, c + y * r];
    const spin = reduce ? REST : (t / 1000) * SPIN;
    ctx.clearRect(0, 0, px, px);
    ctx.lineWidth = dpr;
    ctx.beginPath(); ctx.arc(c, c, r, 0, 2 * Math.PI); ctx.fillStyle = rgba(ink, 0.12); ctx.fill();
    ctx.beginPath();
    for (const line of wire(spin)) line.forEach((p, i) => ctx[i ? "lineTo" : "moveTo"](...at(p)));
    ctx.strokeStyle = rgba(ink, 0.16); ctx.stroke();
    for (const land of lands) {
      const rs = rings(land, spin);
      if (!rs.length) continue;
      ctx.beginPath();
      for (const ring of rs) { ring.forEach((p, i) => ctx[i ? "lineTo" : "moveTo"](...at(p))); ctx.closePath(); }
      ctx.fillStyle = rgba(land.c, 0.55); ctx.fill("nonzero");
      ctx.lineWidth = dpr * 0.8; ctx.strokeStyle = rgba(land.c, 0.95); ctx.stroke(); ctx.lineWidth = dpr;
    }
    ctx.beginPath(); ctx.arc(c, c, r, 0, 2 * Math.PI); ctx.strokeStyle = rgba(ink, 0.6); ctx.stroke();
    if (!reduce) requestAnimationFrame(draw);
  };
  lands = window.ROOMIA_GLOBE || [];
  requestAnimationFrame(draw);
})();

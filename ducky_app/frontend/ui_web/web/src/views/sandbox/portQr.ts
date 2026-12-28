// A QR code for a short address: version 2 (25 × 25), error level L, bytes, mask 0.
// It holds 32 bytes; the longest `http://255.255.255.255:65535` has 28.

const SIZE = 25;
const DATA_BYTES = 34;
const CHECK_BYTES = 10;
const MAX_TEXT = 32;
/** Level L with mask 0, as the standard's own check bits spell it. */
const FORMAT = 0x77c4;

/** Multiplies in GF(2^8) over 0x11D. */
function times(a: number, b: number): number {
  let out = 0;
  for (let i = 7; i >= 0; i--) {
    out = (out << 1) ^ ((out >>> 7) * 0x11d);
    out ^= ((b >>> i) & 1) * a;
  }
  return out;
}

function checkBytes(data: readonly number[]): number[] {
  const divisor = new Array<number>(CHECK_BYTES).fill(0);
  divisor[CHECK_BYTES - 1] = 1;
  let root = 1;
  for (let i = 0; i < CHECK_BYTES; i++) {
    for (let j = 0; j < CHECK_BYTES; j++) divisor[j] = times(divisor[j], root) ^ (divisor[j + 1] ?? 0);
    root = times(root, 2);
  }
  const rest = new Array<number>(CHECK_BYTES).fill(0);
  for (const byte of data) {
    const factor = byte ^ rest.shift()!;
    rest.push(0);
    divisor.forEach((d, i) => (rest[i] ^= times(d, factor)));
  }
  return rest;
}

function codewords(text: string): number[] | null {
  const bytes = [...new TextEncoder().encode(text)];
  if (!bytes.length || bytes.length > MAX_TEXT) return null;
  // Four bits "bytes", eight bits length, the text, four bits end: whole bytes again.
  const nibbles = [4, bytes.length >> 4, bytes.length & 15, ...bytes.flatMap((b) => [b >> 4, b & 15]), 0];
  const data: number[] = [];
  for (let i = 0; i < nibbles.length; i += 2) data.push((nibbles[i] << 4) | nibbles[i + 1]);
  for (let pad = 0xec; data.length < DATA_BYTES; pad ^= 0xec ^ 0x11) data.push(pad);
  return [...data, ...checkBytes(data)];
}

/** The code's rows (true = dark), or null when the text doesn't fit. */
export function qrRows(text: string): boolean[][] | null {
  const words = codewords(text);
  if (!words) return null;
  const dark = Array.from({ length: SIZE }, () => new Array<boolean>(SIZE).fill(false));
  const fixed = Array.from({ length: SIZE }, () => new Array<boolean>(SIZE).fill(false));
  const set = (x: number, y: number, on: boolean) => {
    if (x < 0 || y < 0 || x >= SIZE || y >= SIZE) return;
    dark[y][x] = on;
    fixed[y][x] = true;
  };
  for (let i = 0; i < SIZE; i++) {
    set(6, i, i % 2 === 0);
    set(i, 6, i % 2 === 0);
  }
  for (const [cx, cy] of [[3, 3], [SIZE - 4, 3], [3, SIZE - 4]]) {
    for (let dy = -4; dy <= 4; dy++) {
      for (let dx = -4; dx <= 4; dx++) {
        const ring = Math.max(Math.abs(dx), Math.abs(dy));
        set(cx + dx, cy + dy, ring !== 2 && ring !== 4);
      }
    }
  }
  for (let dy = -2; dy <= 2; dy++) for (let dx = -2; dx <= 2; dx++) set(18 + dx, 18 + dy, Math.max(Math.abs(dx), Math.abs(dy)) !== 1);
  const bit = (i: number) => ((FORMAT >>> i) & 1) === 1;
  for (let i = 0; i <= 5; i++) set(8, i, bit(i));
  set(8, 7, bit(6));
  set(8, 8, bit(7));
  set(7, 8, bit(8));
  for (let i = 9; i < 15; i++) set(14 - i, 8, bit(i));
  for (let i = 0; i < 8; i++) set(SIZE - 1 - i, 8, bit(i));
  for (let i = 8; i < 15; i++) set(8, SIZE - 15 + i, bit(i));
  set(8, SIZE - 8, true);

  let at = 0;
  for (let right = SIZE - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5;
    const up = ((right + 1) & 2) === 0;
    for (let step = 0; step < SIZE; step++) {
      const y = up ? SIZE - 1 - step : step;
      for (const x of [right, right - 1]) {
        if (fixed[y][x]) continue;
        const on = at < words.length * 8 && ((words[at >>> 3] >>> (7 - (at & 7))) & 1) === 1;
        at++;
        dark[y][x] = on !== ((x + y) % 2 === 0);
      }
    }
  }
  return dark;
}

/** The dark squares as one SVG path, one unit each. */
export function qrPath(text: string): { size: number; d: string } | null {
  const rows = qrRows(text);
  if (!rows) return null;
  return { size: SIZE, d: rows.flatMap((row, y) => row.flatMap((on, x) => (on ? [`M${x} ${y}h1v1h-1z`] : []))).join("") };
}

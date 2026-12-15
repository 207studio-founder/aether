import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { execFileSync, spawnSync } from "node:child_process";

const PROMO_DIR = path.dirname(fileURLToPath(import.meta.url));
const SCENE_URL = `file://${PROMO_DIR}/scene.html`;
const FRAMES_DIR = "/tmp/aether-motion-frames";
const OUT_MP4 = path.join(PROMO_DIR, "aether-launch.mp4");
const OUT_POSTER = path.join(PROMO_DIR, "poster.png");
const OUT_SHEET = path.join(PROMO_DIR, "contact-sheet.png");

const browserScript = `
import fs from "node:fs/promises";
import path from "node:path";

const SCENE_URL = ${JSON.stringify(SCENE_URL)};
const FRAMES_DIR = ${JSON.stringify(FRAMES_DIR)};

const task = await taskSpace("render aether motion graphic");
const page = task.page("p1");
let ok = false;
try {
  await page.goto(SCENE_URL);
  await page.waitForFunction(() => Boolean(window.AETHER_MOTION && window.AETHER_MOTION.renderFrame), undefined, { timeout: 10000 });
  const meta = await page.evaluate(() => ({
    width: window.AETHER_MOTION.width || 1920,
    height: window.AETHER_MOTION.height || 1080,
    fps: window.AETHER_MOTION.fps || 30,
    durationSec: window.AETHER_MOTION.durationSec || 15,
    posterFrame: window.AETHER_MOTION.posterFrame ?? null,
  }));
  const totalFrames = Math.max(1, Math.round(meta.fps * meta.durationSec));
  const chunk = 12;
  for (let start = 0; start < totalFrames; start += chunk) {
    const end = Math.min(totalFrames, start + chunk);
    const urls = await page.evaluate(({ s, e, tot }) => {
      const c = document.querySelector("canvas");
      const out = [];
      for (let f = s; f < e; f++) {
        window.AETHER_MOTION.renderFrame(f, tot);
        out.push(c.toDataURL("image/jpeg", 0.94));
      }
      return out;
    }, { s: start, e: end, tot: totalFrames });
    for (let i = 0; i < urls.length; i++) {
      const idx = start + i;
      const b64 = urls[i].split(",")[1];
      await fs.writeFile(path.join(FRAMES_DIR, \`frame_\${String(idx).padStart(4, "0")}.jpg\`), Buffer.from(b64, "base64"));
    }
  }
  const posterIdx = meta.posterFrame !== null ? Math.min(totalFrames - 1, Math.max(0, meta.posterFrame)) : Math.floor(totalFrames * 0.58);
  const posterUrl = await page.evaluate(({ f, tot }) => {
    const c = document.querySelector("canvas");
    window.AETHER_MOTION.renderFrame(f, tot);
    return c.toDataURL("image/png");
  }, { f: posterIdx, tot: totalFrames });
  await fs.writeFile(${JSON.stringify(OUT_POSTER)}, Buffer.from(posterUrl.split(",")[1], "base64"));
  console.log(JSON.stringify({ meta, totalFrames, posterIdx }));
  ok = true;
} finally {
  await task.finish({ keep: [] }).catch(() => {});
}
if (!ok) process.exit(1);
`;

await fs.rm(FRAMES_DIR, { recursive: true, force: true });
await fs.mkdir(FRAMES_DIR, { recursive: true });

const egoRes = spawnSync("ego-browser", ["nodejs"], {
  input: browserScript,
  encoding: "utf8",
  stdio: ["pipe", "pipe", "pipe"],
  maxBuffer: 32 * 1024 * 1024,
});
const rawOut = `${egoRes.stdout || ""}\n${egoRes.stderr || ""}`;
if (egoRes.status !== 0) {
  throw new Error(`ego-browser exited ${egoRes.status}: ${rawOut.slice(-600)}`);
}
const lines = rawOut.trim().split("\n");
const jsonLine = [...lines].reverse().find((l) => {
  const t = l.trim();
  return t.startsWith("{") && t.includes("totalFrames");
});
if (!jsonLine) {
  throw new Error("Missing render metadata JSON from ego-browser: " + rawOut.slice(-400));
}
const info = JSON.parse(jsonLine);
const fps = String(info.meta.fps || 30);

execFileSync(
  "ffmpeg",
  [
    "-nostdin",
    "-y",
    "-v",
    "error",
    "-framerate",
    fps,
    "-i",
    path.join(FRAMES_DIR, "frame_%04d.jpg"),
    "-c:v",
    "libx264",
    "-profile:v",
    "high",
    "-level",
    "4.1",
    "-pix_fmt",
    "yuv420p",
    "-crf",
    "17",
    "-movflags",
    "+faststart",
    OUT_MP4,
  ],
  { stdio: ["ignore", "pipe", "pipe"] },
);

const step = Math.max(1, Math.floor((info.totalFrames - 1) / 8));
execFileSync(
  "ffmpeg",
  [
    "-nostdin",
    "-y",
    "-v",
    "error",
    "-i",
    path.join(FRAMES_DIR, "frame_%04d.jpg"),
    "-vf",
    `select='not(mod(n,${step}))',scale=640:360,tile=3x3:padding=8:margin=8:color=0x0b1020`,
    "-frames:v",
    "1",
    OUT_SHEET,
  ],
  { stdio: ["ignore", "pipe", "pipe"] },
);

const stat = await fs.stat(OUT_MP4);
const probe = execFileSync(
  "ffprobe",
  [
    "-v",
    "error",
    "-select_streams",
    "v:0",
    "-show_entries",
    "stream=width,height,r_frame_rate,nb_frames,codec_name:format=duration,size",
    "-of",
    "json",
    OUT_MP4,
  ],
  { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
);
console.log("MP4_BYTES:", stat.size);
console.log("FFPROBE:", probe.trim());

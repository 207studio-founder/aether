// Renders promo/scene.html -> frames, keyframes, poster, contact sheet and (full mode) aether-launch.mp4.
//   AETHER_PROMO_KEYFRAMES_ONLY=1  fast audit pass (16 sheet frames + keyframes + poster, no mp4)
//   AETHER_PROMO_AUDIO=/path.m4a   mux narration/underscore into the mp4
import fs from "node:fs/promises";
import { existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { execFileSync, spawnSync } from "node:child_process";

const PROMO_DIR = path.dirname(fileURLToPath(import.meta.url));
const SCENE_URL = `file://${PROMO_DIR}/scene.html`;
const FRAMES_DIR = "/tmp/aether-motion-frames";
const OUT_MP4 = path.join(PROMO_DIR, "aether-launch.mp4");
const OUT_POSTER = path.join(PROMO_DIR, "poster.png");
const OUT_SHEET = path.join(PROMO_DIR, "contact-sheet.png");
const KEYS_ONLY = process.env.AETHER_PROMO_KEYFRAMES_ONLY === "1";
const AUDIO = process.env.AETHER_PROMO_AUDIO;

const browserScript = `
import fs from "node:fs/promises";
import path from "node:path";
const SCENE_URL = ${JSON.stringify(SCENE_URL)};
const FRAMES_DIR = ${JSON.stringify(FRAMES_DIR)};
const KEYS_ONLY = ${JSON.stringify(KEYS_ONLY)};
const pad = (n, w) => String(n).padStart(w, "0");
const save = (file, url) => fs.writeFile(file, Buffer.from(url.split(",")[1], "base64"));

const task = typeof createTaskSpace === "function"
  ? await createTaskSpace("render aether motion graphic")
  : await taskSpace("render aether motion graphic");
const page = task.page("p1");
let ok = false;
try {
  await page.goto(SCENE_URL);
  await page.waitForFunction(() => Boolean(window.AETHER_MOTION && window.AETHER_MOTION.renderFrame), undefined, { timeout: 15000 });
  // Fonts must be resolved before frame 0, otherwise canvas text falls back silently.
  const fonts = await page.evaluate(async () => {
    await window.AETHER_MOTION.ready;
    await document.fonts.ready;
    const want = ["500 40px Newsreader", "italic 400 40px Newsreader", "600 20px Inter", "600 20px 'JetBrains Mono'"];
    return Object.fromEntries(want.map((f) => [f, document.fonts.check(f) && [...document.fonts].some((x) => x.status === "loaded" && f.includes(x.family.replace(/['"]/g, "")))]));
  });
  const meta = await page.evaluate(() => {
    const m = window.AETHER_MOTION;
    return { width: m.width, height: m.height, fps: m.fps, durationSec: m.durationSec, posterFrame: m.posterFrame, keyframes: m.keyframes || [] };
  });
  const totalFrames = Math.round(meta.fps * meta.durationSec);
  const grab = (frames, type, q) => page.evaluate(({ frames, tot, type, q }) => {
    const c = document.querySelector("canvas");
    return frames.map((f) => { window.AETHER_MOTION.renderFrame(f, tot); return c.toDataURL(type, q); });
  }, { frames, tot: totalFrames, type, q });

  if (!KEYS_ONLY) {
    const chunk = 15;
    for (let s = 0; s < totalFrames; s += chunk) {
      const frames = Array.from({ length: Math.min(chunk, totalFrames - s) }, (_, i) => s + i);
      const urls = await grab(frames, "image/jpeg", 0.94);
      await Promise.all(urls.map((u, i) => save(path.join(FRAMES_DIR, "frame_" + pad(s + i, 4) + ".jpg"), u)));
    }
  }
  // 16 evenly spaced frames across the whole arc for the 4x4 contact sheet.
  const sheetFrames = Array.from({ length: 16 }, (_, i) => Math.min(totalFrames - 1, Math.round(((i + 0.5) / 16) * totalFrames)));
  for (let i = 0; i < 16; i += 4) {
    const urls = await grab(sheetFrames.slice(i, i + 4), "image/png");
    await Promise.all(urls.map((u, j) => save(path.join(FRAMES_DIR, "sheet_" + pad(i + j, 2) + ".png"), u)));
  }
  for (let i = 0; i < meta.keyframes.length; i++) {
    const f = Math.min(totalFrames - 1, Math.round(meta.keyframes[i] * meta.fps));
    await save(path.join(FRAMES_DIR, "key_" + pad(i, 2) + ".png"), (await grab([f], "image/png"))[0]);
  }
  const posterIdx = Math.min(totalFrames - 1, Math.max(0, meta.posterFrame ?? Math.floor(totalFrames * 0.96)));
  await save(${JSON.stringify(OUT_POSTER)}, (await grab([posterIdx], "image/png"))[0]);
  console.log(JSON.stringify({ meta, totalFrames, posterIdx, fonts, sheetFrames }));
  ok = true;
} finally {
  await task.finish({ keep: [] }).catch(() => {});
}
if (!ok) process.exit(1);
`;

const ff = (args) => execFileSync("ffmpeg", ["-nostdin", "-y", "-v", "error", ...args], { stdio: ["ignore", "pipe", "pipe"] });

await fs.rm(FRAMES_DIR, { recursive: true, force: true });
await fs.mkdir(FRAMES_DIR, { recursive: true });

const ego = spawnSync("ego-browser", ["nodejs"], { input: browserScript, encoding: "utf8", maxBuffer: 64 * 1024 * 1024 });
const rawOut = `${ego.stdout || ""}\n${ego.stderr || ""}`;
if (ego.status !== 0) throw new Error(`ego-browser exited ${ego.status}: ${rawOut.slice(-1200)}`);
const jsonLine = rawOut.trim().split("\n").reverse().find((l) => l.trim().startsWith("{") && l.includes("totalFrames"));
if (!jsonLine) throw new Error("Missing render metadata JSON from ego-browser: " + rawOut.slice(-600));
const info = JSON.parse(jsonLine);
console.log("RENDER:", JSON.stringify({ totalFrames: info.totalFrames, posterIdx: info.posterIdx, keyframes: info.meta.keyframes.length }));
console.log("FONTS:", JSON.stringify(info.fonts));
const missing = Object.entries(info.fonts).filter(([, v]) => !v).map(([k]) => k);
if (missing.length) console.warn("WARNING: web fonts not loaded (fallbacks in use):", missing.join(", "));

// 4x4 contact sheet: 620x349 tiles, 16px gutters -> 2560x1476, hairline-coloured border.
ff(["-framerate", "1", "-i", path.join(FRAMES_DIR, "sheet_%02d.png"),
  "-vf", "scale=620:349:flags=lanczos,tile=4x4:padding=16:margin=16:color=0xDDD5C6", "-frames:v", "1", OUT_SHEET]);
console.log("SHEET:", OUT_SHEET, "POSTER:", OUT_POSTER);

if (!KEYS_ONLY) {
  const fps = String(info.meta.fps);
  const withAudio = Boolean(AUDIO && existsSync(AUDIO));
  if (AUDIO && !withAudio) console.warn("WARNING: AETHER_PROMO_AUDIO not found, encoding silent:", AUDIO);
  ff([
    "-framerate", fps, "-i", path.join(FRAMES_DIR, "frame_%04d.jpg"),
    ...(withAudio ? ["-i", AUDIO, "-map", "0:v:0", "-map", "1:a:0"] : []),
    // JPEG frames are full-range; convert to limited-range BT.709 so the stream is true yuv420p (not yuvj420p).
    // Also drop the ICC profile the browser embeds in each JPEG: it survives as stream side data and makes
    // ffprobe's csv output grow a trailing field ("1920,1080,"), which breaks strict downstream checks.
    "-vf", "sidedata=mode=delete:type=ICC_PROFILE,scale=in_range=full:out_range=tv:out_color_matrix=bt709,format=yuv420p",
    "-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709",
    "-c:v", "libx264", "-profile:v", "high", "-level", "4.1", "-pix_fmt", "yuv420p", "-crf", "17",
    "-r", fps, "-fps_mode", "cfr",   // (-vsync was removed in ffmpeg 8; -fps_mode is its replacement)
    ...(withAudio ? ["-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2", "-shortest"] : []),
    "-movflags", "+faststart", OUT_MP4,
  ]);
  const probe = execFileSync("ffprobe", ["-v", "error", "-show_entries",
    "stream=codec_type,codec_name,profile,width,height,r_frame_rate,nb_frames,pix_fmt,sample_rate,channels,duration:format=duration,size,bit_rate",
    "-of", "json", OUT_MP4], { encoding: "utf8" });
  console.log("MP4_BYTES:", (await fs.stat(OUT_MP4)).size, "AUDIO:", withAudio);
  console.log("FFPROBE:", probe.trim());
}

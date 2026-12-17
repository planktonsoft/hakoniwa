import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");
const PORT = Number(process.env.PORT || 3000);
const HOST = "0.0.0.0";

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".png": "image/png",
  ".svg": "image/svg+xml",
  ".toml": "text/plain; charset=utf-8",
};

function safeResolve(base, urlPath) {
  const clean = decodeURIComponent(urlPath.split("?")[0]).replace(/^\/+/, "");
  const full = path.resolve(base, clean);
  if (!full.startsWith(base + path.sep) && full !== base) return null;
  return full;
}

function sendJson(res, status, data) {
  const body = JSON.stringify(data);
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Cache-Control": "no-store",
  });
  res.end(body);
}

function readConfigSummary() {
  const tomlPath = path.join(ROOT, "hakoniwa.toml");
  const exists = fs.existsSync(tomlPath);
  return {
    version: "0.5.0",
    hasConfig: exists,
    harnesses: ["claude", "gemini", "antigravity", "codex", "opencode"],
    rustModules: fs
      .readdirSync(path.join(ROOT, "src"))
      .filter((f) => f.endsWith(".rs"))
      .sort(),
  };
}

const server = http.createServer((req, res) => {
  const urlPath = (req.url || "/").split("?")[0];

  if (urlPath === "/api/health") {
    return sendJson(res, 200, { ok: true, service: "hakoniwa-preview" });
  }

  if (urlPath === "/api/status") {
    return sendJson(res, 200, readConfigSummary());
  }

  if (urlPath === "/" || urlPath === "/index.html") {
    const htmlPath = path.join(__dirname, "index.html");
    fs.readFile(htmlPath, (err, content) => {
      if (err) {
        res.writeHead(500, { "Content-Type": "text/plain; charset=utf-8" });
        res.end("Failed to load preview");
        return;
      }
      res.writeHead(200, {
        "Content-Type": MIME[".html"],
        "Cache-Control": "no-store",
      });
      res.end(content);
    });
    return;
  }

  if (urlPath.startsWith("/assets/")) {
    const assetPath = safeResolve(path.join(ROOT, "assets"), urlPath.slice("/assets/".length));
    if (!assetPath || !fs.existsSync(assetPath) || !fs.statSync(assetPath).isFile()) {
      res.writeHead(404);
      res.end("Not found");
      return;
    }
    const ext = path.extname(assetPath).toLowerCase();
    res.writeHead(200, {
      "Content-Type": MIME[ext] || "application/octet-stream",
      "Cache-Control": "public, max-age=300",
    });
    fs.createReadStream(assetPath).pipe(res);
    return;
  }

  res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
  res.end("Not found");
});

server.listen(PORT, HOST, () => {
  console.log(`Hakoniwa preview listening on http://${HOST}:${PORT}`);
});

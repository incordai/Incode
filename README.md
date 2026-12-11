# Incode — Autonomous Coding Harness & Multi-Provider Runtime

**Incode** is Incord's headless autonomous coding harness with structured JSON / NDJSON streaming, OS sandboxing, local code review, and Watchman multi-key provider pooling.

> This public repository hosts **documentation, public issue tracking, and SHA-256 verified binary releases** for Incode. To drive Incode programmatically from TypeScript or Python, install the official thin SDK below.

---

## Install via Official SDK

### TypeScript / Node.js (`@incordai/sdk`)
```bash
npm install @incordai/sdk
```

```ts
import { IncordClient } from "@incordai/sdk";

const incord = new IncordClient();

// Run a headless coding task with structured JSON usage/cost output
const res = await incord.incode.runTask("Add unit tests for src/auth.ts", {
  workspace: process.cwd(),
  permissionMode: "workspace-write",
});

// Or stream NDJSON events in real time
for await (const event of incord.incode.streamTask("Refactor parser", { workspace: process.cwd() })) {
  console.log(event.type);
}
```

### Python (`incord-sdk`)
```bash
pip install incord-sdk
```

```python
from incord import IncordClient

incord = IncordClient()
res = incord.incode.run_task("Add unit tests for src/auth.py", workspace=".")
print(res.result, res.cost_usd)
```

---

## Headless CLI & Binary Releases
Configure `admin.json` and API routes directly on headless servers via `incode config`, download SHA-256 verified prebuilt binaries for macOS (Apple Silicon / Intel), Linux (`x64` / `arm64`), and Windows (`x64`) from the [Releases](https://github.com/incordai/Incode/releases) tab, or install **Watchman v1.0.8** (Desktop or Linux headless CLI, which bundles and manages Incode automatically).

## Links
- **Official SDK v0.2.2 (TypeScript & Python):** https://github.com/incordai/incord-sdk
- **npm:** https://www.npmjs.com/package/@incordai/sdk
- **PyPI:** https://pypi.org/project/incord-sdk/
- **Documentation:** https://incord.ai/docs
- **Benchmarks:** https://incord.ai/benchmarks · https://github.com/incordai/watchman-benchmarks
- **Watchman v1.0.8 (Desktop + Linux Headless CLI):** https://incord.ai/download
- **Security & Vulnerability Reports:** security@incord.ai

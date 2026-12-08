#!/usr/bin/env node
/**
 * 静态 `skill://` 资源的 MCP stdio server（rust-sdk#308 验收 fixture）。
 * Static `skill://` MCP stdio server (rust-sdk#308 acceptance fixture).
 *
 * 与 mutable-mcp-server 相反：本 server **从不**主动发送任何 `notifications/*`（尤其不发
 * `resources/list_changed`），只提供固定的 `resources/list` 与 `resources/read`。
 * 用于验证「标准 stdio provider 启动时提供静态资源清单」场景下，Computer 必须：
 *   - 连接（start/restart/transparent reconnect）即 eager 首装；
 *   - 断开 → 孤儿（不可见，文件保留）；重连且仍声明 → 恢复；
 *   - 成功完成的全量列表是移除权威。
 *
 * 帧格式：换行分隔 JSON，对齐 rmcp 0.11.0（MCP spec 2025-03-26）。
 */

const readline = require("readline");

const SERVER_INFO = { name: "static-skill-mcp-server", version: "1.0.0" };
const HOST = "skill://static";

const SKILL_NAME = "greeter";
const SKILL_URI = `${HOST}/${SKILL_NAME}`;
const SKILL_MD_URI = `${SKILL_URI}/SKILL.md`;

const SKILL_MD = [
  "---",
  `name: ${SKILL_NAME}`,
  "description: static greeting skill",
  "---",
  "# Greeter",
  "",
  "A static skill served by resources/list.",
  "",
].join("\n");

const TOOLS = [
  {
    name: "noop",
    description: "Returns a fixed string",
    inputSchema: { type: "object", properties: {}, required: [] },
  },
];

function ok(id, result) {
  return { jsonrpc: "2.0", id, result };
}
function err(id, code, message) {
  return { jsonrpc: "2.0", id, error: { code, message } };
}

function handleRequest(request) {
  const { id, method, params } = request;

  switch (method) {
    case "initialize":
      return ok(id, {
        protocolVersion: "2025-03-26",
        // resources 声明 listChanged=false：本 server 不会主动发 list_changed。
        capabilities: {
          tools: { listChanged: false },
          resources: { listChanged: false, subscribe: false },
        },
        serverInfo: SERVER_INFO,
      });

    case "notifications/initialized":
      return null;

    case "tools/list":
      return ok(id, { tools: TOOLS });

    case "tools/call": {
      const toolName = params && params.name;
      if (toolName === "noop") {
        return ok(id, { content: [{ type: "text", text: "noop" }], isError: false });
      }
      return err(id, -32601, `Unknown tool: ${toolName}`);
    }

    case "resources/list":
      return ok(id, {
        resources: [
          {
            uri: SKILL_URI,
            name: SKILL_NAME,
            mimeType: "text/markdown",
            _meta: { source: "resources" },
          },
          {
            uri: SKILL_MD_URI,
            name: "SKILL.md",
            mimeType: "text/markdown",
          },
        ],
      });

    case "resources/read": {
      const uri = params && params.uri;
      if (uri === SKILL_MD_URI || uri === SKILL_URI) {
        return ok(id, {
          contents: [{ uri: SKILL_MD_URI, mimeType: "text/markdown", text: SKILL_MD }],
        });
      }
      return err(id, -32002, `Resource not found: ${uri}`);
    }

    case "ping":
      return ok(id, {});

    default:
      return err(id, -32601, `Method not found: ${method}`);
  }
}

const rl = readline.createInterface({ input: process.stdin, terminal: false });

rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let request;
  try {
    request = JSON.parse(trimmed);
  } catch (e) {
    return;
  }
  const resp = handleRequest(request);
  if (resp !== null && resp !== undefined) {
    process.stdout.write(JSON.stringify(resp) + "\n");
  }
});

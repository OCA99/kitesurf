// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// An embedder of the dist this module is loaded beside, with a fixture command extension that
// opens and loads a tab through ctx.dispatch, as a client of the asking connection would.
import { KitesurfEngine, loadPageApplication } from "./index.js";

export * from "./index.js";

/** Sends the commands a client would to open `url` in a new tab on the connection behind `ctx`.
 *  @returns {Promise<{ targetId: string, sessionId: string, ids: number[] }>} */
async function openTab(ctx, url) {
  const ids = [];
  const send = async (method, params, sessionId) => {
    const id = -1 - ids.length;
    ids.push(id);
    const response = await ctx.dispatch({ id, method, params, sessionId });
    if ("error" in response) throw new Error(`${method}: ${response.error.message}`);
    return response.result;
  };
  const { targetId } = await send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  await send("Page.enable", {}, sessionId);
  await send("Page.navigate", { url }, sessionId);
  return { targetId, sessionId, ids };
}

/** Answers Kitesurf.openFixtureTab and leaves every other method to the engine.
 *  @returns {Promise<{ handled: boolean, result?: unknown }>} */
async function extension(ctx, req) {
  if (req.method !== "Kitesurf.openFixtureTab") return { handled: false };
  return { handled: true, result: await openTab(ctx, String(req.params?.url)) };
}

export default class CommandExtensionEngine extends KitesurfEngine {
  /** Open a real page in a single RPC and hand its DOM capability to the caller.
   *  @returns {Promise<object>} */
  async openApplication() {
    const entry = loadPageApplication(this.env, this.ctx, {
      origin: "https://app.example",
      egress: this.ctx.exports.DeniedOutbound({}),
      modules: {
        "program.js": `export default function append(text) {
          document.body.appendChild(document.createTextNode(text));
          return document.body.textContent;
        }`,
      },
      entryModule: `
        import { RpcTarget } from "cloudflare:workers";
        import { PageScript } from "./page.js";
        import append from "./program.js";
        export class PageApplication extends PageScript {
          async open() {
            const session = this.openSession();
            await this.navigate("<!doctype html><body></body>", "https://app.example/");
            const host = this;
            return new class extends RpcTarget {
              async append(text) {
                const value = append(text);
                const stats = await host.queryDom("getMemoryStats", {});
                return { value, blocks: stats.bridge.boaCode.blocksRun };
              }
              [Symbol.dispose]() { session[Symbol.dispose](); }
            }();
          }
        }
      `,
    });
    return entry.open();
  }

  /** The engine's own host, with the fixture extension as its command extension.
   *  @returns {object} */
  host() {
    return { ...super.host(), createCdpCommandExtension: () => extension };
  }
}

// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

#[cfg(hotpath_wasm)]
mod samples;

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::num::NonZeroUsize;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use tungstenite::{Message, WebSocket};

const ARTICLE: &str =
    include_str!("../../../packages/engine/test/fixtures-worker/assets/bench-static.html");
const TIMEOUT: Duration = Duration::from_secs(30);

struct Page {
    socket: WebSocket<TcpStream>,
    id: u64,
    #[cfg(hotpath_wasm)]
    samples: samples::Samples,
}

impl Page {
    fn connect(port: u16) -> Result<Self> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        stream.set_nodelay(true)?;
        let (socket, _) =
            tungstenite::client(format!("ws://{addr}/devtools/page/kitesurf"), stream)?;
        Ok(Self {
            socket,
            id: 0,
            #[cfg(hotpath_wasm)]
            samples: samples::Samples::default(),
        })
    }

    fn call(&mut self, method: &'static str, params: Value) -> Result<Value> {
        hotpath::measure_block!(method, self.round_trip(method, params))
    }

    fn round_trip(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let request = json!({"id": self.id, "method": method, "params": params});
        self.socket.send(Message::text(request.to_string()))?;
        loop {
            let message = self
                .socket
                .read()
                .with_context(|| format!("waiting for {method}"))?;
            let Message::Text(text) = message else {
                continue;
            };
            let mut reply: Value = serde_json::from_str(&text)?;
            if reply["id"] != self.id {
                continue;
            }
            ensure!(reply["error"].is_null(), "{method}: {}", reply["error"]);
            return Ok(reply["result"].take());
        }
    }

    fn memory(&mut self, reset: bool) -> Result<u64> {
        let stats = self.call("Kitesurf.getMemoryStats", json!({"resetPeak": reset}))?;
        let pages = stats["byTarget"]
            .as_object()
            .context("missing page memory stats")?;
        ensure!(pages.len() == 1, "expected one page target");
        let page = pages.values().next().context("missing page target")?;
        #[cfg(hotpath_wasm)]
        self.samples
            .record(&page["bridge"]["swapAlloc"]["hotpath"], "")?;
        let key = if reset { "liveBytes" } else { "peakLiveBytes" };
        page["bridge"]["swapAlloc"][key]
            .as_u64()
            .context("missing PageScript allocator stats")
    }
}

#[hotpath::main(report = "functions-timing")]
fn profile(page: &mut Page, iterations: NonZeroUsize) -> Result<()> {
    let frame = page.call("Page.getFrameTree", json!({}))?;
    let id = frame["frameTree"]["frame"]["id"]
        .as_str()
        .context("missing frame id")?;
    let mut highest = (0, 0);
    for _ in 0..iterations.get() {
        page.call(
            "Page.setDocumentContent",
            json!({"frameId": id, "html": ARTICLE}),
        )?;
        let baseline = page.memory(true)?;
        let mutation = page.call(
            "Runtime.evaluate",
            json!({
                "expression": "document.body.style.maxWidth = '36em'; document.body.style.maxWidth",
                "returnByValue": true
            }),
        )?;
        ensure!(
            mutation["result"]["value"] == "36em",
            "article mutation failed: {mutation}"
        );
        let metrics = page.call("Page.getLayoutMetrics", json!({}))?;
        let height = metrics["cssContentSize"]["height"]
            .as_f64()
            .context("missing layout")?;
        let viewport = metrics["cssLayoutViewport"]["clientHeight"]
            .as_f64()
            .context("missing viewport")?;
        ensure!(height > viewport, "article did not fill the viewport");
        let screenshot = page.call("Page.captureScreenshot", json!({"format": "png"}))?;
        ensure!(
            screenshot["data"]
                .as_str()
                .is_some_and(|png| png.starts_with("iVBORw0KGgo")),
            "missing PNG"
        );
        let peak = page.memory(false)?;
        if peak > highest.0 {
            highest = (peak, baseline);
        }
    }
    #[cfg(hotpath_wasm)]
    ensure!(!page.samples.is_empty(), "no Wasm timing samples received");
    let (peak, baseline) = highest;
    eprintln!(
        "PageScript Wasm peak live bytes: {peak} (after load: {baseline}, growth: {})",
        peak - baseline
    );
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let port = args.next().context("missing workerd port")?.parse()?;
    let iterations = args
        .next()
        .as_deref()
        .unwrap_or("10")
        .parse()
        .context("expected a positive iteration count")?;
    let mut page = Page::connect(port)?;
    eprintln!("Profiling {iterations} documents on workerd via CDP");
    profile(&mut page, iterations)?;
    page.socket.close(None)?;
    Ok(())
}

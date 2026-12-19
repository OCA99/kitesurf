// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

test("navigation scripts preserve closures and canvas buffer identity", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><script>
    class Query {
      constructor() {this.map=new Map([['x',4]])}
      nested() {return ()=>Array.from(['x'], id=>this.map.get(id))}
    }
    const ctx=new OffscreenCanvas(120,120).getContext('2d');
    ctx.fillStyle='rgb(233,184,108)';
    ctx.fillRect(0,0,60,120);
    const rgba=ctx.getImageData(0,0,120,120).data;
    const words=new Uint32Array(rgba.buffer);
    window.result=new Blob([rgba]).arrayBuffer().then(buffer=>[
      new Query().nested()(), words.length,words[0]>>>24,words[100]>>>24,
      new DataView(buffer).getUint8(3)
    ]);
  </script>`,
  );
  expect(await page.evaluate(() => Reflect.get(window, "result"))).toEqual([
    [4],
    14400,
    255,
    0,
    255,
  ]);
});

test("data SVG on canvas keeps transparency, vector pixels and transformed XHTML", async ({
  page,
}) => {
  await setContent(
    page,
    `<!doctype html><script>
    window.result=new Promise((resolve,reject)=>{
      const img=new Image();
      img.onerror=()=>reject(Error("SVG decode"));
      img.onload=()=>{
        const canvas=document.createElement('canvas');
        canvas.width=100;canvas.height=80;
        const ctx=canvas.getContext('2d');
        ctx.drawImage(img,0,0);
        const pixel=(x,y)=>Array.from(ctx.getImageData(x,y,1,1).data);
        resolve([pixel(0,0),pixel(20,20),pixel(75,55)]);
      };
      img.src="data:image/svg+xml;charset=utf-8,"+encodeURIComponent(
       '<svg xmlns="http://www.w3.org/2000/svg" width="100" height="80" viewBox="10 10 100 80">'+
       '<rect x="20" y="20" width="20" height="20" fill="#ff0000"/>'+
       '<g transform="matrix(1,0,0,1,80,60)"><foreignObject width="15" height="15">'+
       '<div xmlns="http://www.w3.org/1999/xhtml" style="width:15px;height:15px;background:blue"></div>'+
       '</foreignObject></g></svg>');
    });
  </script>`,
  );
  expect(await page.evaluate(() => Reflect.get(window, "result"))).toEqual([
    [0, 0, 0, 0],
    [255, 0, 0, 255],
    [0, 0, 255, 255],
  ]);
});

test("SVG parsed as XML retains the root and case-sensitive viewBox", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><script>
 const doc=new DOMParser().parseFromString('<svg xmlns="http://www.w3.org/2000/svg" viewBox="1 2 3 4"><rect width="3"/></svg>', 'image/svg+xml')
 const root=doc.documentElement;
 root.setAttribute("width","3");
 window.result=[root.nodeName,root.namespaceURI,root.getAttribute("viewBox"),root.getAttribute("viewbox"),root.firstElementChild.localName,new XMLSerializer().serializeToString(root).includes('width="3"')];
 </script>`,
  );
  expect(await page.evaluate(() => Reflect.get(window, "result"))).toEqual([
    "svg",
    "http://www.w3.org/2000/svg",
    "1 2 3 4",
    null,
    "rect",
    true,
  ]);
});

test("frame style resolution uses the frame's document", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><style>p{margin:0}</style><p>parent</p><iframe></iframe><script>
 const frame=document.querySelector('iframe').contentDocument;
 const p=frame.createElement('p');
 frame.body.appendChild(p);
 window.result=[getComputedStyle(document.querySelector('p')).marginTop,getComputedStyle(p).marginTop];
 </script>`,
  );
  expect(await page.evaluate(() => Reflect.get(window, "result"))).toEqual(["0px", "16px"]);
});

test("page blob URLs deliver image bytes and settle the full-document drain", async ({ page }) => {
  const warnings: string[] = [];
  page.on("console", (msg) => {
    if (msg.text().includes("image drain timed out")) warnings.push(msg.text());
  });
  await setContent(
    page,
    `<!doctype html><body><script>
    window.result=new Promise((resolve,reject)=>{
      const canvas=document.createElement("canvas")
      canvas.width=3;canvas.height=2;
      const ctx=canvas.getContext("2d")
      ctx.fillStyle="#ff0022";ctx.fillRect(0,0,3,2)
      canvas.toBlob(blob=>{
        const url=URL.createObjectURL(blob)
        const image=new Image()
        document.body.appendChild(image)
        image.onload=()=>{
          ctx.clearRect(0,0,3,2)
          ctx.drawImage(image,0,0)
          URL.revokeObjectURL(url)
          resolve([image.naturalWidth,...ctx.getImageData(1,1,1,1).data])
        }
        image.onerror=()=>reject(Error("blob image did not load"))
        image.src=url
      })
    })
  </script>`,
  );
  expect(await page.evaluate(() => Reflect.get(window, "result"))).toEqual([3, 255, 0, 34, 255]);
  const session = await page.createCDPSession();
  const pdf = await session.send("Page.printToPDF", { printBackground: true });
  expect(pdf.data.startsWith("JVBER")).toBe(true);
  expect(warnings).toEqual([]);
}, 20000);

import { chromium } from '../apps/web/node_modules/@playwright/test/index.mjs';
import { spawn } from 'node:child_process';
import { mkdtemp, mkdir, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { resolve, join } from 'node:path';
import { createHash } from 'node:crypto';
import { createServer } from 'node:net';
import assert from 'node:assert/strict';
const repo=resolve(import.meta.dirname,'..');
const root=await mkdtemp(join(tmpdir(),'flux-browser-'));
const probe=createServer();await new Promise((ok,fail)=>{probe.once('error',fail);probe.listen(0,'127.0.0.1',ok)});
const port=probe.address().port;await new Promise(ok=>probe.close(ok));
const downloads=join(root,'downloads');await mkdir(downloads);await mkdir(join(downloads,'existing'));
const child=spawn(resolve(process.env.FLUX_BINARY??join(repo,'target/debug/fluxd')),['--port',String(port),'--data',join(root,'data'),'--downloads',downloads,'--web',join(repo,'apps/web/dist'),'--disable-dht','--disable-trackers','--shutdown-on-stdin-eof'],{stdio:['pipe','pipe','pipe']});
let log='';child.stdout.on('data',v=>log+=v);child.stderr.on('data',v=>log+=v);
let browser;
try{
 const origin='http://127.0.0.1:'+port;
 const deadline=Date.now()+20000;let setup;
 while(Date.now()<deadline){
   if(child.exitCode!==null)throw new Error('daemon exited');
   setup=log.match(/Local setup code \(one time\): ([a-f0-9]{64})/)?.[1];
   if(setup){try{if((await fetch(origin+'/api/status')).ok)break}catch{}}
   await new Promise(r=>setTimeout(r,100));
 }
 assert.ok(setup,'setup code unavailable');
 browser=await chromium.launch({headless:true});
 const context=await browser.newContext({locale:'en-US',viewport:{width:1280,height:800}});
 const page=await context.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));
 await page.goto(origin);
 await page.getByLabel('Theme',{exact:true}).selectOption('dark');
 await page.reload();
 assert.equal(await page.getByLabel('Theme',{exact:true}).inputValue(),'dark');
 await page.getByLabel('Theme',{exact:true}).selectOption('glass');
 await page.getByLabel('Language',{exact:true}).selectOption('tr-TR');
 await page.reload();
 assert.equal(await page.getByLabel('Dil',{exact:true}).inputValue(),'tr-TR');
 await page.getByLabel('Dil',{exact:true}).selectOption('en-US');
 await page.getByLabel('Setup code',{exact:true}).fill(setup);
 await page.getByLabel('Password (at least 12 characters)',{exact:true}).fill('browser-test-password-123');
 await page.locator('form select').selectOption('direct');
 await page.getByLabel('Confirm password',{exact:true}).fill('wrong-password-123');
 await page.getByRole('button',{name:'Create local administrator',exact:true}).click();
 await page.getByRole('alert').getByText('Passwords do not match.',{exact:true}).waitFor();
 assert.equal((await (await fetch(origin+'/api/status')).json()).initialized,false);
 await page.getByLabel('Confirm password',{exact:true}).fill('browser-test-password-123');
 await page.getByRole('button',{name:'Create local administrator',exact:true}).click();
 await page.getByRole('heading',{name:/Transfers/}).first().waitFor();
 const folderResponse=page.waitForResponse(r=>r.url().includes('/api/files/list?path=')&&r.request().method()==='GET');
 await page.getByRole('button',{name:'Choose existing folder',exact:true}).click();
 assert.equal((await folderResponse).status(),200);
 await page.getByTestId('destination-select').selectOption('existing');
 assert.equal(await page.getByLabel('Download subfolder (optional)',{exact:true}).inputValue(),'existing');
 const payload=Buffer.from('flux browser fixture');
 const piece=createHash('sha1').update(payload).digest();
 const metainfo=Buffer.concat([Buffer.from('d4:infod6:lengthi'+payload.length+'e4:name11:fixture.bin12:piece lengthi16384e6:pieces20:'),piece,Buffer.from('ee')]);
 const path=join(root,'fixture.torrent');await writeFile(path,metainfo);
 await page.locator('input[type=file]').setInputFiles(path);
 await page.getByRole('button',{name:'Add',exact:true}).click();
 await page.getByText('Added: 1 · Failed: 0',{exact:true}).waitFor();
 await page.getByText('fixture.bin',{exact:true}).first().waitFor();
 // CI fixture served by GitHub over public HTTPS, never a mocked response.
 if(process.env.FLUX_TEST_HTTPS_URL){
   const urlField=page.getByPlaceholder('https://example.org/file.torrent',{exact:true});
   await urlField.fill(process.env.FLUX_TEST_HTTPS_URL);
   const added=page.waitForResponse(r=>r.url().endsWith('/api/torrents')&&r.request().method()==='POST');
   await page.getByRole('button',{name:'Add',exact:true}).click();
   assert.equal((await added).status(),200);
   await page.getByText('hello.txt',{exact:true}).first().waitFor();
   console.log('PASS public HTTPS metainfo import');
 }
 const rootListing=page.waitForResponse(r=>r.url().endsWith('/api/files/list?path=')&&r.request().method()==='GET');
 await page.getByRole('button',{name:'Files & media',exact:true}).click();
 const listing=await rootListing;assert.equal(listing.status(),200);
 assert.ok((await listing.json()).entries.some(e=>e.directory&&e.name==='existing'));
 const entry=page.locator('article.torrent').filter({has:page.getByText('▸ existing',{exact:true})});
 const opened=page.waitForResponse(r=>r.url().endsWith('/api/files/list?path=existing')&&r.request().method()==='GET');
 await entry.getByRole('button',{name:'Open folder',exact:true}).click();
 assert.equal((await opened).status(),200);
 await page.getByRole('heading',{name:'Files & media · /existing',exact:true}).waitFor();
 await page.setViewportSize({width:390,height:844});
 assert.ok(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth+2),'mobile horizontal overflow');
 await page.getByRole('button',{name:'Sign out',exact:true}).click();
 await page.getByRole('heading',{name:'Sign in',exact:true}).waitFor();
 assert.deepEqual(errors,[]);
 console.log('PASS browser: first setup, login, folder picker, actual torrent upload, scoped files, mobile layout, logout');
} finally {
 await browser?.close();
 child.stdin.end();
 if(child.exitCode===null){await Promise.race([new Promise(ok=>child.once('exit',ok)),new Promise(ok=>setTimeout(ok,15000))]);}
 if(child.exitCode===null)child.kill('SIGKILL');
 await rm(root,{recursive:true,force:true});
}

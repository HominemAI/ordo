// TEMPORARY: measures the WebKit "filled box is empty" failure. Removed before review.
import { expect, test, type Page } from '@playwright/test';
import { join } from '../people.js';
import { addNote, noteInList, unique } from '../support.js';

const record = () => {
  const w = window as any;
  w.__log = [];
  const t0 = performance.now();
  const say = (s: string) => w.__log.push(`${(performance.now() - t0).toFixed(1)} ${s}`);
  w.__say = say;
  const d = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!;
  Object.defineProperty(HTMLInputElement.prototype, 'value', {
    ...d,
    set(v) {
      if ((this as any).id === 'new-title') say(`SET value ${JSON.stringify(v)} was ${JSON.stringify(d.get!.call(this))} ${new Error().stack?.split('\n').slice(1, 5).join(' < ')}`);
      d.set!.call(this, v);
    },
  });
  for (const type of ['beforeinput', 'input', 'change', 'focus', 'blur', 'select', 'keydown', 'online', 'offline'])
    window.addEventListener(type, (e: any) => {
      const el = e.target as any;
      say(`${type} on ${el?.id || el?.nodeName || 'window'} data=${JSON.stringify(e.data)} type=${e.inputType} value=${JSON.stringify(el?.nodeName === 'INPUT' ? d.get!.call(el) : undefined)} sel=${el?.nodeName === 'INPUT' ? `${el.selectionStart}-${el.selectionEnd}` : ''}`);
    }, true);
  document.addEventListener('selectionchange', () => {
    const a = document.activeElement as any;
    say(`selectionchange active=${a?.id || a?.nodeName} ranges=${getSelection()?.rangeCount}`);
  });
  const has = () => document.getElementById('new-title');
  let last: Element | null = null;
  new MutationObserver((ms) => {
    const now = has();
    if (now !== last) say(`new-title ${last ? 'replaced' : 'mounted'} ${!!now}`);
    last = now;
    say(`mutations ${ms.length}`);
  }).observe(document, { childList: true, subtree: true });
};

async function tryFill(page: Page, tag: string, i: number, lost: string[]): Promise<void> {
  const box = page.getByLabel('New note', { exact: true });
  await page.evaluate((s) => (window as any).__log.push(s), `--- fill ${tag} ${i}`);
  const text = unique('fill-');
  await box.fill(text);
  const now = await box.inputValue();
  if (now !== text) {
    await page.waitForTimeout(500);
    const later = await box.inputValue();
    const log = await page.evaluate(() => (window as any).__log.slice(-45).join('\n'));
    lost.push(`${tag} ${i}: now=${now} later=${later}\n${log}`);
  }
  await box.fill('');
}

for (const n of [1, 2, 3]) {
  test(`diag ${n}: a filled box keeps its text`, async ({ browser }, info) => {
    test.skip(info.project.name !== 'webkit', 'the failure was in WebKit');
    test.setTimeout(420_000);
    const ada = await join(browser, 'Ada');
    await ada.page.addInitScript(record);
    await ada.page.reload();
    const title = unique('offline-any-');
    await addNote(ada.page, title, 'Kept.');
    const lost: string[] = [];
    const until = Date.now() + 300_000;
    let i = 0;
    for (; Date.now() < until; i++) {
      await ada.context.setOffline(true);
      await expect(ada.page.getByText('You are offline. These are')).toBeVisible();
      await noteInList(ada.page, title).click();
      await ada.page.getByRole('button', { name: 'Close' }).click();
      await ada.context.setOffline(false);
      await expect(ada.page.getByText('You are offline.', { exact: false })).toHaveCount(0);
      await tryFill(ada.page, 'after-online', i, lost);
      await tryFill(ada.page, 'plain', i, lost);
    }
    console.log(`DIAG webkit ${n}: ${i} rounds, ${lost.length} lost\n${lost.slice(0, 4).join('\n=====\n')}`);
    await ada.context.close();
  });
}

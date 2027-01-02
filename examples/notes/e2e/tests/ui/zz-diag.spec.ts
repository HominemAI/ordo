// TEMPORARY: measures the WebKit "filled box is empty" failure. Removed before review.
import { expect, test } from '@playwright/test';
import { join } from '../people.js';
import { noteInList, unique } from '../support.js';

// Listeners only: nothing patched, no observer, and no extra call before the fill.
const record = () => {
  const log: string[] = ((window as any).__log = []);
  for (const type of ['beforeinput', 'input', 'focus', 'blur', 'online', 'offline'])
    window.addEventListener(type, (e: any) => {
      const el = e.target;
      log.push(`${performance.now().toFixed(1)} ${type} ${el?.id || el?.nodeName || 'window'} ${e.inputType ?? ''} data=${e.data} value=${el?.value} connected=${el?.isConnected}`);
    }, true);
};

for (const n of [1, 2, 3]) {
  test(`diag ${n}: a filled box keeps its text`, async ({ browser }, info) => {
    test.skip(info.project.name !== 'webkit', 'the failure was in WebKit');
    test.setTimeout(600_000);
    const lost: string[] = [];
    const until = Date.now() + 480_000;
    let i = 0;
    while (Date.now() < until) {
      const ada = await join(browser, 'Ada');
      const page = ada.page;
      await page.addInitScript(record);
      await page.reload();
      const box = page.getByLabel('New note', { exact: true });
      await expect(box).toBeVisible();
      for (let k = 0; k < 25; k++, i++) {
        const title = unique('offline-any-');
        await box.fill(title);
        await page.getByLabel('New note text').fill('Kept on the device.');
        if ((await box.inputValue()) !== title) { lost.push(`${i} first fill`); continue; }
        await page.getByRole('button', { name: 'Add note' }).click();
        await expect(noteInList(page, title)).toBeVisible();
        await ada.context.setOffline(true);
        await expect(page.getByText('You are offline. These are the notes this device holds.')).toBeVisible();
        await box.fill('not while offline');
        await expect(page.getByRole('button', { name: 'Add note' })).toBeDisabled();
        await box.fill('');
        await noteInList(page, title).click();
        await expect(page.getByLabel('Title', { exact: true })).toHaveValue(title);
        await page.getByRole('button', { name: 'Close' }).click();
        await ada.context.setOffline(false);
        await expect(page.getByText('You are offline.', { exact: false })).toHaveCount(0);
        const text = unique('back-online-');
        await box.fill(text);
        const now = await box.inputValue();
        if (now !== text) lost.push(`${i}: now=${now}\n${await page.evaluate(() => (window as any).__log.slice(-25).join('\n'))}`);
        await box.fill('');
      }
      await ada.context.close();
    }
    console.log(`DIAG webkit ${n}: ${i} rounds, ${lost.length} lost\n${lost.slice(0, 4).join('\n=====\n')}`);
  });
}

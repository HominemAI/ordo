/**
 * What the screenshot specs share. A picture is only compared in the CI
 * runner's container (docs/howto-e2e.md, "Screenshots"). The `screenshots`
 * projects exist only when E2E_SCREENSHOTS is set (playwright.config.ts).
 *
 * The measures against false flags live here and in playwright.config.ts:
 * fixed note titles and names, the mouse parked off the page, focus removed,
 * the notes written a clear second apart so their order cannot tie, one
 * bundled font, and a mask over everything that changes per run.
 */

import { readFileSync } from 'node:fs';
import { expect, type Locator, type Page } from '@playwright/test';
import { addNote, noteInList } from '../support.js';

/**
 * The page asks for `system-ui`, which is another font on another runner
 * image. Pictures are taken in one font that travels with the tests, so a
 * picture changes when the page does and not when the runner does.
 */
const FONT_CSS =
  [400, 700]
    .map((weight) => {
      const file = new URL(
        `../../node_modules/@fontsource/dejavu-sans/files/dejavu-sans-latin-${weight}-normal.woff2`,
        import.meta.url,
      );
      const data = readFileSync(file).toString('base64');
      return `@font-face { font-family: 'Pictures'; font-weight: ${weight}; src: url(data:font/woff2;base64,${data}) format('woff2'); }`;
    })
    .join('\n') + `\n*, *::before, *::after, *::placeholder { font-family: 'Pictures' !important; }`;

/** Where a person's account id sits: the footer. */
export function perRun(page: Page): Locator[] {
  return [page.locator('footer')];
}

/**
 * Put the page in a rest state, then compare it with its picture. The picture
 * is named by the screen, and the project adds its own folder.
 */
export async function matches(page: Page, name: string, mask: Locator[] = []): Promise<void> {
  // No hover style from where the last click left the mouse, no focus ring.
  await page.mouse.move(0, 0);
  await page.evaluate(() => {
    (document.activeElement as HTMLElement | null)?.blur();
    window.scrollTo(0, 0);
  });
  await page.addStyleTag({ content: FONT_CSS });
  await page.evaluate(async () => {
    // Fails here, by name, if the font did not load: never a silent fallback.
    await Promise.all(['400', '700'].map((w) => document.fonts.load(`${w} 16px Pictures`)));
    await document.fonts.ready;
  });
  await expect(page).toHaveScreenshot(`${name}.png`, {
    fullPage: true,
    animations: 'disabled',
    caret: 'hide',
    mask: [...mask, ...perRun(page)],
    maskColor: '#ff00ff',
  });
}

/**
 * Notes with fixed titles. Each is written a clear second after the last: a
 * note is stamped to the second, and two with the same stamp could swap places.
 */
export const NOTES = [
  { title: 'Groceries', body: 'Bread, eggs, coffee.', tags: 'home' },
  { title: 'Meeting notes', body: 'Agree the plan.\nSend the summary.', tags: 'work, ideas' },
  { title: 'Reading list', body: 'Three books for the trip.', tags: 'home, ideas' },
] as const;

export async function writeNotes(page: Page, notes: readonly (typeof NOTES)[number][] = NOTES): Promise<void> {
  for (const n of notes) {
    await addNote(page, n.title, n.body, n.tags);
    await page.waitForTimeout(1_100);
  }
  await expect(noteInList(page, notes[0]!.title)).toBeVisible();
}

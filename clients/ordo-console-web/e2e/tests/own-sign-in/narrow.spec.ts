/**
 * The screens of the console's own sign-in on a phone: sign-in, a recovery
 * code, a code from `ordo console recover`, the codes, and Owners.
 */

import { expect, test } from '@playwright/test';
import { fits, open, person, shownCodes } from '../support';
import { recoverCode, savedAndContinue, signOut } from './support';

test("the console's own sign-in fits a phone: sign-in, a recover code, codes and Owners", async ({ browser }) => {
  const { context, page, problems } = await person(browser);

  await page.goto('/');
  await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
  await fits(page);
  await page.getByRole('button', { name: /Use a recovery code/ }).click();
  await fits(page);
  await page.getByRole('button', { name: 'Back to sign in' }).click();

  await page.getByRole('button', { name: 'Have an invite code?' }).click();
  await fits(page);
  await page.getByLabel('Code').fill(recoverCode());
  await page.getByRole('button', { name: 'Continue with a passkey' }).click();
  await expect(page.getByRole('heading', { name: 'Your new passkey is ready' })).toBeVisible();
  await shownCodes(page);
  await fits(page);
  await savedAndContinue(page);
  await fits(page);

  await open(page, 'Owners');
  await expect(page.getByRole('heading', { name: 'Owners' })).toBeVisible();
  await fits(page);
  await expect(page.getByRole('button', { name: 'Make an invite code' })).toBeInViewport({ ratio: 1 });
  await expect(page.getByRole('button', { name: 'Sign out' })).toBeInViewport({ ratio: 1 });
  await signOut(page);

  expect(problems).toEqual([]);
  await context.close();
});

import { expect, test } from '@playwright/test';
import { add, another, inStock, makeStaff, money, named, orders, signUp, stack } from '../support.js';

test('a customer places an order with 2 lines and sees both lines and the total', async ({ page, browser }) => {
  await signUp(page, named('Ada'), stack().shop);
  const mine = orders(page, 'My orders');
  await expect(page.getByText('No orders yet.')).toBeVisible();
  const [first, second] = await inStock(page, 2);

  await test.step('add 2 products, set the quantities and place the order', async () => {
    await add(page, first!, 2);
    await add(page, second!, 3);
    await page.getByLabel('Note (optional)').fill('Leave at the door');
    await page.getByRole('button', { name: 'Place order' }).click();
    await expect(page.getByRole('status')).toHaveText('Order placed.');
  });
  const seen = async () => {
    await expect(mine).toHaveCount(1);
    await expect(mine).toContainText(`Total ${money(first!.cents * 2 + second!.cents * 3)}`);
    await expect(mine).toContainText('Note: Leave at the door');
    const lines = mine.getByRole('listitem');
    await expect(lines).toHaveCount(2);
    await expect(lines.filter({ hasText: `2 x ${first!.name}, ${money(first!.cents * 2)}` })).toHaveCount(1);
    await expect(lines.filter({ hasText: `3 x ${second!.name}, ${money(second!.cents * 3)}` })).toHaveCount(1);
  };
  await test.step('the order shows both lines and their total', seen);
  await test.step('a reload shows the same', async () => {
    await page.reload();
    await seen();
  });
  await test.step('another customer sees none of it', async () => {
    const other = await another(browser, named('Bo'), stack().shop);
    await expect(other.getByText('No orders yet.')).toBeVisible();
    await expect(orders(other, 'My orders')).toHaveCount(0);
    await other.context().close();
  });
});

test('a line with quantity 0 is refused, the page shows which line, and no order is left', async ({ page }) => {
  await signUp(page, named('Cy'), stack().shop);
  const [good, wrong] = await inStock(page, 2);
  const quantity = (name: string) => page.getByLabel(`Quantity of ${name}`, { exact: true });

  await test.step('the refusal is on the wrong line, and names it', async () => {
    await add(page, good!, 1);
    await add(page, wrong!, 0);
    await page.getByRole('button', { name: 'Place order' }).click();
    await expect(page.getByRole('alert')).toHaveText(
      `The order was not placed. ${wrong!.name}: The quantity must be 1 or more.`,
    );
    await expect(quantity(wrong!.name)).toHaveAttribute('aria-invalid', 'true');
    await expect(quantity(wrong!.name)).toHaveAccessibleDescription('The quantity must be 1 or more.');
    await expect(quantity(good!.name)).toHaveAttribute('aria-invalid', 'false');
  });
  await test.step('the good line left no order behind', async () => {
    // Asked of the deployment, so the page keeps what was typed.
    const token = await page.evaluate(() => JSON.parse(sessionStorage.getItem('ordo-shopfront.shop')!).token as string);
    const answer = await page.request.get(`${stack().door}/op/myOrders`, {
      headers: { Origin: stack().shop, Authorization: `Bearer ${token}`, 'X-Ordo-Space': stack().space },
    });
    expect(answer.status(), await answer.text()).toBe(200);
    expect((await answer.json()).rows).toEqual([]);
  });
  await test.step('put the quantity right, and the same order is placed once', async () => {
    await quantity(wrong!.name).fill('1');
    await expect(page.getByRole('alert')).toHaveCount(0);
    await page.getByRole('button', { name: 'Place order' }).click();
    await expect(page.getByRole('status')).toHaveText('Order placed.');
    await page.reload();
    await expect(orders(page, 'My orders')).toHaveCount(1);
    await expect(orders(page, 'My orders').getByRole('listitem')).toHaveCount(2);
  });
});

test('staff ship every line of an order, or none of them when one is out of stock', async ({ page, browser }) => {
  const customer = named('Dee');
  await signUp(page, customer, stack().shop);
  const [first, second] = await inStock(page, 2);
  const order = async (quantities: [number, number]) => {
    await add(page, first!, quantities[0]);
    await add(page, second!, quantities[1]);
    await page.getByRole('button', { name: 'Place order' }).click();
    await expect(page.getByRole('status')).toHaveText('Order placed.');
  };

  const staff = await another(browser, named('Sal'), stack().admin);
  await test.step('a person who is not staff is shown no orders', async () => {
    await expect(staff.getByText("This console is for the shop's staff.")).toBeVisible();
    makeStaff(await staff.locator('code').innerText());
    await staff.reload();
  });
  const waiting = orders(staff, 'Orders').filter({ hasText: customer });

  await test.step('ship an order of 2 lines, and the customer sees both shipped', async () => {
    await order([1, 1]);
    await staff.getByRole('button', { name: 'Reload' }).click();
    await waiting.getByLabel('Carrier').fill('PostNorth');
    await waiting.getByRole('button', { name: 'Mark shipped' }).click();
    await expect(waiting).toHaveCount(0);
    await page.reload();
    await expect(orders(page, 'My orders').getByText(/^Shipped .* with PostNorth$/)).toHaveCount(2);
  });
  await test.step('an order the stock cannot fill ships neither line, and names the one', async () => {
    await order([1, 1000]);
    await staff.getByRole('button', { name: 'Reload' }).click();
    await waiting.getByRole('button', { name: 'Mark shipped' }).click();
    await expect(waiting.getByRole('alert')).toHaveText(
      `Nothing was shipped. ${second!.name}: There is not enough in stock.`,
    );
    await page.reload();
    await expect(orders(page, 'My orders').getByText('Waiting to ship')).toHaveCount(2);
  });
  await staff.context().close();
});

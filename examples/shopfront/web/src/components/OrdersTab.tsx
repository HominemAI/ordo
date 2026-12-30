import type { OrdoClient } from '@hominemai/ordo-sdk/core/client.js';
import { useState } from 'react';
import { lineRefusal } from '../errors.js';
import { shipped, stamp, when, withLines } from '../format.js';
import { allOrderLines, allOrders, markShipped, type AllOrderLinesRow, type AllOrdersRow } from '../generated/ops.js';
import { useAct, useLoad } from '../hooks.js';
import { Problem } from './Account.js';

type Filter = 'all' | 'waiting' | 'shipped';
type Order = AllOrdersRow & { readonly lines: readonly AllOrderLinesRow[] };

/** What a refused line means here, in the staff's words. */
const WORDS = {
  check_violation: 'There is not enough in stock.',
  expected_absent: 'This was shipped already. Reload the orders.',
} as const;

/** Every order the caller may read, with a way to mark one shipped. */
export function OrdersTab({ client }: { client: OrdoClient }) {
  const orders = useLoad(
    async (): Promise<readonly Order[]> =>
      withLines(...(await Promise.all([allOrders(client).rows(), allOrderLines(client).rows()]))),
    [client],
  );
  const [filter, setFilter] = useState<Filter>('waiting');
  const rows = (orders.data ?? []).filter((o) => filter === 'all' || (filter === 'shipped') === o.lines.every(shipped));

  return (
    <section aria-labelledby="orders-title">
      <h2 id="orders-title">Orders</h2>
      <div className="row">
        <label htmlFor="order-filter">Show</label>
        <select id="order-filter" value={filter} onChange={(e) => setFilter(e.target.value as Filter)}>
          <option value="waiting">Waiting to ship</option>
          <option value="shipped">Shipped</option>
          <option value="all">All</option>
        </select>
        <button type="button" onClick={orders.reload}>
          Reload
        </button>
      </div>
      <Problem text={orders.error} />
      {orders.loading && <p className="hint">Loading.</p>}
      {!orders.loading && rows.length === 0 && <p className="hint">No orders here.</p>}
      <ul className="plain">
        {rows.map((o) => (
          <OrderRow key={o.id} order={o} client={client} onShipped={orders.reload} />
        ))}
      </ul>
    </section>
  );
}

function OrderRow(props: { order: Order; client: OrdoClient; onShipped: () => void }) {
  const { order, client } = props;
  const [carrier, setCarrier] = useState('');
  const act = useAct();
  const id = `ship-${order.id}`;
  const waiting = order.lines.filter((l) => !shipped(l));
  const wrong = lineRefusal(act.refusal, WORDS);
  const wrongName = wrong === null ? undefined : waiting[wrong.index]?.productName;

  const ship = async () => {
    const ok = await act.run(() =>
      markShipped(client, {
        shipped: stamp(),
        carrier: carrier.trim(),
        lines: waiting.map((l) => ({ line: l.id, product: l.product, quantity: l.quantity })),
      }).commit(),
    );
    if (ok) props.onShipped();
  };

  return (
    <li className="card">
      <strong>Total {order.total}</strong>
      <div className="hint">
        {order.customer}, placed {when(order.placed)}
      </div>
      {order.note !== '' && order.note !== null && <div className="hint">Note: {order.note}</div>}
      <ul className="lines">
        {order.lines.map((l) => (
          <li key={l.id}>
            {l.quantity} x {l.productName}, {l.total}
            {shipped(l) && (
              <div className="hint">
                Shipped {when(l.shipped)}
                {l.carrier ? ` with ${l.carrier}` : ''}
              </div>
            )}
          </li>
        ))}
      </ul>
      {waiting.length > 0 && (
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void ship();
          }}
        >
          <label htmlFor={id}>Carrier</label>
          <input id={id} value={carrier} onChange={(e) => setCarrier(e.target.value)} disabled={act.busy} />
          <div className="row">
            <button type="submit" className="primary" disabled={act.busy}>
              Mark shipped
            </button>
          </div>
          <Problem text={wrongName === undefined ? act.error : `Nothing was shipped. ${wrongName}: ${wrong?.text}`} />
        </form>
      )}
    </li>
  );
}

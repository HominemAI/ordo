import { useMemo, useState } from 'react';
import { AccountStrip, Problem, SignedOut, Starting } from './components/Account.js';
import { OrderForm, type CartLine } from './components/OrderForm.js';
import { byCategory, colorOf, shipped, tagsOf, when, withLines } from './format.js';
import { catalogue, me, myOrderLines, myOrders, productsWhere, type CatalogueRow } from './generated/ops.js';
import { useLoad } from './hooks.js';
import type { Session } from './session.js';
import { useSubdomain } from './subdomain.js';

export const SHOP_KEY = 'ordo-shopfront.shop';

/** The shop: customers browse the catalogue, order, and see their orders. */
export function ShopPage() {
  const sub = useSubdomain(SHOP_KEY);
  if (sub.starting) return <Starting />;
  if (sub.session === null) {
    return <SignedOut title="Shop" text="Sign in to order." sub={sub} />;
  }
  return <Shop session={sub.session} onSignOut={sub.forget} notice={sub.error} />;
}

function Shop(props: { session: Session; onSignOut: () => void; notice: string | null }) {
  const { session } = props;
  const client = useMemo(() => session.client(), [session]);
  const who = useLoad(() => me(client).fetch().then((p) => p.rows[0] ?? null), [client]);
  const orders = useLoad(
    async () => withLines(...(await Promise.all([myOrders(client).rows(), myOrderLines(client).rows()]))),
    [client],
  );
  const [cart, setCart] = useState<readonly CartLine[]>([]);
  const add = (product: CatalogueRow) =>
    setCart((lines) =>
      lines.some((l) => l.product.id === product.id) ? lines : [...lines, { product, quantity: '1' }],
    );
  const [color, setColor] = useState('');
  const all = useLoad(() => catalogue(client).rows(), [client]);
  const shown = useLoad(
    () => productsWhere(client, { color }).rows(),
    [client, color],
    color !== '',
  );

  const products: readonly CatalogueRow[] = (color === '' ? all.data : shown.data) ?? [];
  const colors = useMemo(
    () => [...new Set((all.data ?? []).map((p) => colorOf(p.attributes)).filter((c): c is string => c !== null))].sort(),
    [all.data],
  );

  return (
    <main>
      <header>
        <h1>Shop</h1>
        <AccountStrip name={who.data?.displayName ?? null} memberId={who.data?.id ?? null} onSignOut={props.onSignOut} />
      </header>
      <Problem text={props.notice} />
      <Problem text={who.error} />

      <section aria-labelledby="catalogue-title">
        <h2 id="catalogue-title">Catalogue</h2>
        <div className="row">
          <label htmlFor="color">Colour</label>
          <select id="color" value={color} onChange={(e) => setColor(e.target.value)}>
            <option value="">All colours</option>
            {colors.map((c) => (
              <option key={c} value={c}>
                {c}
              </option>
            ))}
          </select>
        </div>
        <Problem text={color === '' ? all.error : shown.error} />
        {(color === '' ? all.loading : shown.loading) && <p className="hint">Loading.</p>}
        {!all.loading && products.length === 0 && <p className="hint">Nothing to show.</p>}
        {byCategory(products).map(([category, rows]) => (
          <div key={category}>
            <h3>{category}</h3>
            <ul className="grid">
              {rows.map((p) => (
                <ProductCard
                  key={p.id}
                  product={p}
                  inOrder={cart.some((l) => l.product.id === p.id)}
                  onAdd={() => add(p)}
                />
              ))}
            </ul>
          </div>
        ))}
      </section>

      <OrderForm client={client} lines={cart} onChange={setCart} onOrdered={orders.reload} />

      <section aria-labelledby="orders-title">
        <h2 id="orders-title">My orders</h2>
        <Problem text={orders.error} />
        {orders.data?.length === 0 && <p className="hint">No orders yet.</p>}
        <ul className="plain">
          {(orders.data ?? []).map((o) => (
            <li key={o.id} className="card">
              <strong>Total {o.total}</strong>
              <div className="hint">Placed {when(o.placed)}</div>
              {o.note !== '' && o.note !== null && <div className="hint">Note: {o.note}</div>}
              <ul className="lines">
                {o.lines.map((l) => (
                  <li key={l.id}>
                    {l.quantity} x {l.productName}, {l.total}
                    <div className="hint">
                      {shipped(l)
                        ? `Shipped ${when(l.shipped)}${l.carrier ? ` with ${l.carrier}` : ''}`
                        : 'Waiting to ship'}
                    </div>
                  </li>
                ))}
              </ul>
            </li>
          ))}
        </ul>
      </section>
    </main>
  );
}

function ProductCard(props: { product: CatalogueRow; inOrder: boolean; onAdd: () => void }) {
  const { product } = props;
  const out = product.stock <= 0;
  return (
    <li className="card">
      <h4>{product.name}</h4>
      <div className="price">{product.price}</div>
      <div className={out ? 'error' : 'hint'}>{out ? 'Out of stock' : `${product.stock} in stock`}</div>
      <div className="tags">
        {tagsOf(product.attributes).map(([k, v]) => (
          <span key={k} className="tag">
            {k}: {v}
          </span>
        ))}
      </div>
      <div className="row">
        <button
          type="button"
          onClick={props.onAdd}
          disabled={out || props.inOrder}
          aria-label={`${props.inOrder ? 'In your order' : 'Add to order'}: ${product.name}`}
        >
          {props.inOrder ? 'In your order' : 'Add to order'}
        </button>
      </div>
    </li>
  );
}

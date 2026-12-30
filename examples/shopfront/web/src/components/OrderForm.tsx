import type { OrdoClient } from '@hominemai/ordo-sdk/core/client.js';
import { useState, type FormEvent } from 'react';
import { lineRefusal } from '../errors.js';
import { stamp } from '../format.js';
import type { ProductsId } from '../generated/ids.js';
import { placeOrder, type CatalogueRow } from '../generated/ops.js';
import { useAct } from '../hooks.js';
import { Problem } from './Account.js';

/** A product the person chose, and the quantity as they typed it. */
export interface CartLine {
  readonly product: CatalogueRow;
  readonly quantity: string;
}

/** What a refused line means here, in the shop's words. */
const WORDS = {
  check_violation: 'The quantity must be 1 or more.',
  bound_violation: 'That is more of one product than an order may hold.',
  invalid_param: 'The quantity must be a whole number.',
  missing_param: 'The quantity must be a whole number.',
  not_found: 'The shop does not sell this any more.',
} as const;

/**
 * The order being made: its lines, a note, and one button that sends them all
 * in one call. The page does not check a quantity itself. The deployment
 * does, and its refusal names the line, which is shown under that line.
 */
export function OrderForm(props: {
  readonly client: OrdoClient;
  readonly lines: readonly CartLine[];
  readonly onChange: (lines: readonly CartLine[]) => void;
  readonly onOrdered: () => void;
}) {
  const { client, lines } = props;
  const [note, setNote] = useState('');
  const [done, setDone] = useState(false);
  const act = useAct();
  const wrong = lineRefusal(act.refusal, WORDS);
  const wrongName = wrong === null ? undefined : lines[wrong.index]?.product.name;

  // A refusal names a place in the lines that were sent, so it goes when they change.
  const change = (next: readonly CartLine[]) => {
    act.clear();
    setDone(false);
    props.onChange(next);
  };

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setDone(false);
    const ok = await act.run(() =>
      placeOrder(client, {
        placed: stamp(),
        note,
        lines: lines.map((l) => ({ product: l.product.id as ProductsId, quantity: Number(l.quantity) })),
      }).commit(),
    );
    if (ok) {
      props.onChange([]);
      setNote('');
      setDone(true);
      props.onOrdered();
    }
  };

  return (
    <section aria-labelledby="order-title">
      <h2 id="order-title">Your order</h2>
      {lines.length === 0 ? (
        <p className="hint">Add a product from the catalogue.</p>
      ) : (
        <form className="card" aria-labelledby="order-title" noValidate onSubmit={(e) => void submit(e)}>
          <ul className="plain">
            {lines.map((l, i) => {
              const id = `line-${l.product.id}`;
              const problem = wrong?.index === i ? wrong.text : null;
              return (
                <li key={l.product.id}>
                  <label htmlFor={id}>Quantity of {l.product.name}</label>
                  <div className="row line">
                    <input
                      id={id}
                      type="number"
                      inputMode="numeric"
                      min={1}
                      step={1}
                      value={l.quantity}
                      disabled={act.busy}
                      aria-invalid={problem !== null}
                      aria-describedby={problem === null ? undefined : `${id}-problem`}
                      onChange={(e) =>
                        change(lines.map((x, at) => (at === i ? { ...x, quantity: e.target.value } : x)))
                      }
                    />
                    <button
                      type="button"
                      disabled={act.busy}
                      aria-label={`Remove ${l.product.name}`}
                      onClick={() => change(lines.filter((_, at) => at !== i))}
                    >
                      Remove
                    </button>
                  </div>
                  {problem !== null && (
                    <p id={`${id}-problem`} className="error">
                      {problem}
                    </p>
                  )}
                </li>
              );
            })}
          </ul>
          <label htmlFor="order-note">Note (optional)</label>
          <input id="order-note" value={note} onChange={(e) => setNote(e.target.value)} disabled={act.busy} />
          <div className="row">
            <button type="submit" className="primary" disabled={act.busy}>
              Place order
            </button>
          </div>
          <Problem
            text={wrongName === undefined ? act.error : `The order was not placed. ${wrongName}: ${wrong?.text}`}
          />
        </form>
      )}
      <p role="status" className="hint">
        {done ? 'Order placed.' : ''}
      </p>
    </section>
  );
}

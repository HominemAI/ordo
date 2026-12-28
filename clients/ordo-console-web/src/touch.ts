import { ConsoleCallError } from './api';
import { touch } from './identity';

/**
 * Run `f`; if the console asks for a fresh touch, take one and run it again.
 * Every write that changes what runs or who may change it needs a passkey
 * touch in the last 5 minutes.
 *
 * `f` runs again from the top, so it must make **one** write (or only
 * idempotent ones). The retry is safe because a refused call changed
 * nothing; a closure that made a first write and was then refused on a
 * second would repeat the first. Chain two writes as two `withTouch` calls.
 * Every caller was checked against it on 2026-10-29: each passes one call
 * from `api.ts`'s helpers.
 */
export async function withTouch<T>(f: () => Promise<T>): Promise<T> {
  try {
    return await f();
  } catch (e) {
    if (!(e instanceof ConsoleCallError && e.code === 'step_up_required')) throw e;
  }
  // The reauth runs here when this host may use
  // the passkey, else the page goes to the service (`touch()` throws
  // `reauth_redirect` if the browser did not leave); the person repeats the
  // action after the return.
  // The token the next call carries holds the touch; it answers the door's
  // presence_required too.
  await touch();
  return f();
}

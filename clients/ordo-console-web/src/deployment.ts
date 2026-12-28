/** The deployment this console manages, as the console reaches it. */

import { get } from './api';

/** Where the door is and whether it answers (`GET door`). */
export interface Door {
  door: string;
  /** Whether the door answered `GET /health/live`. */
  reachable: boolean;
  reachError: string | null;
}

export const readDoor = (): Promise<Door> => get<Door>('door');

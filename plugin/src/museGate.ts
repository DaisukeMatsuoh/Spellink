// One owner for Muse-write delivery at a time, across every screen
// and the resident listener. They used to each hold a bridge
// connection and ask for deliveries independently; two owners asking
// at once interleaved their frames and the connection dropped
// mid-delivery (device, 2027-01-01). The first to acquire owns
// delivery until it releases; others only watch.
import {trace} from './trace';

let owner: string | null = null;

export function acquireMuseGate(name: string): boolean {
  if (owner === name) {
    return true;
  }
  if (owner !== null) {
    trace('museGate.busy', {d: `${name} waits for ${owner}`});
    return false;
  }
  owner = name;
  trace('museGate.acquire', {d: name});
  return true;
}

export function releaseMuseGate(name: string): void {
  if (owner === name) {
    owner = null;
    trace('museGate.release', {d: name});
  }
}

export function museGateOwner(): string | null {
  return owner;
}

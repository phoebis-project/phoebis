/** Calls `changed` when the tab hides or shows. */
export const onVisibility = (changed: () => void): (() => void) => {
  document.addEventListener('visibilitychange', changed);
  return () => document.removeEventListener('visibilitychange', changed);
};

let loginOver = false;
const listeners = new Set<() => void>();

/** Marks the session as ended under a kept view, or as live again, and tells each poll. */
export function restForLogin(ended: boolean): void {
  loginOver = ended;
  for (const listener of listeners) listener();
}

/** Whether a poll starts no read: the tab is hidden, or the login stands over the kept view. */
export const pollsRest = (): boolean => document.hidden || loginOver;

/** Calls `changed` when either cause of the rest may have changed. */
export const onPollsRest = (changed: () => void): (() => void) => {
  listeners.add(changed);
  const offVisible = onVisibility(changed);
  return () => {
    listeners.delete(changed);
    offVisible();
  };
};

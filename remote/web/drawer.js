// The phone drawer: whether it is open, and the focus that follows it.
import { $ } from './dom.js';

let drawerOpen = false;
export const isDrawerOpen = () => drawerOpen;
// Keep keyboard focus in the phone drawer while the workspace is covered.
export function setDrawer(open) {
  const wasOpen = drawerOpen; drawerOpen = open;
  $('side').setAttribute('data-open', String(open)); $('menu').setAttribute('aria-expanded', String(open));
  for (const id of ['workspace-main', 'side-top', 'new']) $(id).inert = open;
  if (open) $('search').focus(); else if (wasOpen) $('menu').focus();
}

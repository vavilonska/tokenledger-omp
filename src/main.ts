import { mount } from 'svelte';
import './styles/tokens.css';
import './styles/base.css';
import './styles/layout.css';
import './styles/components.css';

const target = document.getElementById('app');

if (!target) {
  throw new Error('TokenLedger OMP mount point was not found');
}

const isDetailHost =
  '__TAURI_INTERNALS__' in window &&
  new URLSearchParams(window.location.search).has('detail-popover');
const component = isDetailHost ? import('./lib/DetailPopoverHost.svelte') : import('./App.svelte');

void component.then(({ default: Root }) => mount(Root, { target }));

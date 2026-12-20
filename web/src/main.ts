// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { mount } from 'svelte';
import './styles.css';
import App from './App.svelte';
import { registerShell } from './lib/pwa';

mount(App, { target: document.getElementById('app')! });

// After first paint, so it never competes with the app for the network.
window.addEventListener('load', () => {
  void registerShell({ isSecureContext, serviceWorker: 'serviceWorker' in navigator ? navigator.serviceWorker : undefined });
});

// Safari's pinch gesture ignores the viewport's user-scalable=no; cancel it so the page cannot be zoomed by accident.
document.addEventListener('gesturestart', (e) => e.preventDefault());

import '@testing-library/jest-dom/vitest';
import { cleanup } from '@testing-library/react';
import { afterEach, vi } from 'vitest';

Object.defineProperty(window, 'matchMedia', {
  writable: true,
  value: vi.fn().mockImplementation((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(),
  })),
});
window.HTMLElement.prototype.scrollIntoView = vi.fn();
window.HTMLElement.prototype.hasPointerCapture = vi.fn(() => false);
window.HTMLElement.prototype.setPointerCapture = vi.fn();
window.HTMLElement.prototype.releasePointerCapture = vi.fn();

// jsdom has no layout; positioned popovers need a visible anchor for interaction tests.
window.HTMLElement.prototype.getBoundingClientRect = vi.fn(function (
  this: HTMLElement,
) {
  return this.isConnected ? new DOMRect(0, 0, 240, 160) : new DOMRect();
});
Object.defineProperties(document.documentElement, {
  clientWidth: { configurable: true, value: 1024 },
  clientHeight: { configurable: true, value: 768 },
});

afterEach(() => {
  cleanup();
  location.hash = '';
  localStorage.clear();
});

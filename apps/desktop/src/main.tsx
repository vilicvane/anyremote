import { Component, StrictMode, type ErrorInfo, type ReactNode } from 'react';
import { createRoot } from 'react-dom/client';
import { isTauri } from '@tauri-apps/api/core';
import { App } from './app';
import { BrowserGateway } from './adapters/browser';
import { DesktopGateway } from './adapters/desktop';
import { DirectoryStore } from './state/directory';
import './styles.css';

class ErrorBoundary extends Component<
  { children: ReactNode },
  { failed: boolean }
> {
  state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('Workspace render failed', error, info.componentStack);
  }
  render() {
    return this.state.failed ? (
      <div className="boot-state">
        <h1>界面遇到了一点问题</h1>
        <p>重新加载工作台后再试一次。</p>
        <button className="button primary" onClick={() => location.reload()}>
          重新加载
        </button>
      </div>
    ) : (
      this.props.children
    );
  }
}

const store = new DirectoryStore(
  isTauri() ? new DesktopGateway() : new BrowserGateway(),
);
createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ErrorBoundary>
      <App store={store} />
    </ErrorBoundary>
  </StrictMode>,
);

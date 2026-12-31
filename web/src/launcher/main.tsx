import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import '../styles/theme.css';
import { LauncherApp } from './LauncherApp';

const container = document.getElementById('root');
if (!container) {
  throw new Error('Launcher root element #root not found');
}

createRoot(container).render(
  <StrictMode>
    <LauncherApp />
  </StrictMode>,
);

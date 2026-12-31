import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import '../styles/theme.css';
import { ToastProvider } from '../components/ui';
import { MissionControlApp } from './MissionControlApp';

const container = document.getElementById('root');
if (!container) {
  throw new Error('Mission Control root element #root not found');
}

createRoot(container).render(
  <StrictMode>
    <ToastProvider>
      <MissionControlApp />
    </ToastProvider>
  </StrictMode>,
);

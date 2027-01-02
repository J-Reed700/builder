import { existsSync, mkdirSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import tailwindcss from '@tailwindcss/vite';
import react from '@vitejs/plugin-react';
import { build, defineConfig, type Plugin, type UserConfig } from 'vite';

const rootDir = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(rootDir, '..');

type Surface = 'mission-control' | 'launcher';

/**
 * External synchronous pre-paint theme & accent initializer (`script-src 'self'` CSP-safe).
 * Eliminates dark->light FOUC before React or stylesheets paint.
 */
const THEME_INIT_SCRIPT = `(function(){try{var d=document.documentElement;var s=localStorage.getItem('buildog-remote-theme');var m=window.matchMedia&&window.matchMedia('(prefers-color-scheme: light)').matches?'light':'dark';var t=s==='light'||s==='dark'?s:m;d.setAttribute('data-theme',t);var a=localStorage.getItem('buildog-studio-accent');if(a==='cobalt'||a==='amber'||a==='cyan'||a==='violet'){d.setAttribute('data-accent',a);}if(window.buildogDesktop&&/mac/i.test(navigator.platform||navigator.userAgent||'')){d.setAttribute('data-desktop-mac','true');}}catch(_){}})();\n`;

function surfaceBuildConfig(surface: Surface, chainNext: boolean): UserConfig {
  const isMissionControl = surface === 'mission-control';
  const htmlEntry = resolve(
    rootDir,
    isMissionControl ? 'mission-control.html' : 'launcher.html',
  );
  const outDir = isMissionControl
    ? resolve(repoRoot, 'remote/web')
    : resolve(repoRoot, 'desktop/ui');
  const emittedHtmlName = isMissionControl
    ? 'mission-control.html'
    : 'launcher.html';
  const jsEntryFile = isMissionControl ? 'js/app.js' : 'start.js';
  const cssAssetFile = isMissionControl ? 'style.css' : 'start.css';

  const plugins: Plugin[] = [
    ...react(),
    ...tailwindcss(),
    {
      name: `buildog-finalize-${surface}`,
      apply: 'build',
      async closeBundle() {
        const emittedHtml = resolve(outDir, emittedHtmlName);
        const indexHtml = resolve(outDir, 'index.html');
        if (existsSync(emittedHtml)) {
          if (existsSync(indexHtml)) rmSync(indexHtml);
          renameSync(emittedHtml, indexHtml);
        }
        if (isMissionControl) {
          const jsDir = resolve(outDir, 'js');
          mkdirSync(jsDir, { recursive: true });
          writeFileSync(resolve(jsDir, 'theme-init.js'), THEME_INIT_SCRIPT);
        }
        if (chainNext && isMissionControl) {
          await build({
            configFile: false,
            ...surfaceBuildConfig('launcher', false),
          });
        }
      },
    },
  ];

  return {
    root: rootDir,
    base: isMissionControl ? '/' : './',
    plugins,
    resolve: {
      alias: {
        '@': resolve(rootDir, 'src'),
      },
    },
    build: {
      outDir,
      emptyOutDir: true,
      cssCodeSplit: false,
      sourcemap: false,
      // Launcher stays strictly 3 files (index.html, start.js, start.css) with latin woff2 inlined.
      // Mission Control emits immutable hashed assets/chunks for transport-core directory embed.
      assetsInlineLimit: isMissionControl ? 0 : 120_000,
      chunkSizeWarningLimit: 900,
      rolldownOptions: {
        input: htmlEntry,
        output: {
          codeSplitting: isMissionControl,
          entryFileNames: jsEntryFile,
          chunkFileNames: isMissionControl
            ? 'assets/[name]-[hash].js'
            : '[name].js',
          assetFileNames: (assetInfo) => {
            const names =
              assetInfo.names ?? (assetInfo.name ? [assetInfo.name] : []);
            if (names.some((n) => n.endsWith('.css'))) {
              return cssAssetFile;
            }
            return isMissionControl
              ? 'assets/[name]-[hash][extname]'
              : '[name][extname]';
          },
        },
      },
    },
  };
}

export default defineConfig(({ command }) => {
  if (command === 'serve') {
    return {
      root: rootDir,
      plugins: [react(), tailwindcss()],
      resolve: {
        alias: {
          '@': resolve(rootDir, 'src'),
        },
      },
      build: {
        rolldownOptions: {
          input: {
            'mission-control': resolve(rootDir, 'mission-control.html'),
            launcher: resolve(rootDir, 'launcher.html'),
          },
        },
      },
    };
  }

  const requested = process.env.BUILDOG_SURFACE as Surface | undefined;
  if (requested === 'launcher') {
    return surfaceBuildConfig('launcher', false);
  }
  return surfaceBuildConfig('mission-control', !requested);
});

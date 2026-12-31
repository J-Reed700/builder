// The desktop app that shows this page, or null in a browser. The app defines it before the page loads: `token` signs the page in, and `invoke` calls one of the app's commands.
export const desktop = globalThis.buildogDesktop || null;

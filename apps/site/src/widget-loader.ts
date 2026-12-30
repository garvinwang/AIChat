declare global {
  interface Window {
    Smart?: {
      open?: () => void;
      close?: () => void;
      toggle?: () => void;
      [key: string]: unknown;
    };
  }
}

let loadingPromise: Promise<boolean> | null = null;

export function loadWidget(siteKey: string): Promise<boolean> {
  if (loadingPromise) return loadingPromise;
  if (!siteKey) return Promise.resolve(false);

  loadingPromise = new Promise<boolean>((resolve) => {
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      resolve(ok);
    };
    const timer = window.setTimeout(() => finish(Boolean(window.Smart)), 5000);
    const script = document.createElement('script');
    script.src = '/widget/smart.js';
    script.async = true;
    script.setAttribute('data-site-key', siteKey);
    script.addEventListener('load', () => finish(Boolean(window.Smart)), { once: true });
    script.addEventListener('error', () => finish(false), { once: true });
    document.body.appendChild(script);
  });

  return loadingPromise;
}

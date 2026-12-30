function setupMobileMenu(): void {
  const header = document.querySelector<HTMLElement>('.site-header');
  const toggle = document.querySelector<HTMLButtonElement>('#menu-toggle');
  if (!header || !toggle) return;

  const setOpen = (open: boolean) => {
    header.classList.toggle('nav-open', open);
    toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
    toggle.setAttribute('aria-label', open ? '关闭导航菜单' : '打开导航菜单');
  };

  toggle.addEventListener('click', () => {
    setOpen(!header.classList.contains('nav-open'));
  });

  document.querySelectorAll('#site-nav a').forEach((link) => {
    link.addEventListener('click', () => setOpen(false));
  });

  document.addEventListener('click', (e) => {
    if (!header.classList.contains('nav-open')) return;
    const target = e.target as Node | null;
    if (target && !header.contains(target)) setOpen(false);
  });

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') setOpen(false);
  });
}

function setupNavHighlight(): void {
  if (!('IntersectionObserver' in window)) return;
  const links = Array.from(document.querySelectorAll<HTMLAnchorElement>('#site-nav a[href^="#"]'));
  const sections = links
    .map((link) => document.querySelector<HTMLElement>(link.getAttribute('href') || ''))
    .filter((el): el is HTMLElement => Boolean(el));
  if (sections.length === 0) return;

  const setActive = (id: string) => {
    links.forEach((link) => {
      link.classList.toggle('active', link.getAttribute('href') === `#${id}`);
    });
  };

  const observer = new IntersectionObserver(
    (entries) => {
      const visible = entries
        .filter((entry) => entry.isIntersecting)
        .sort((a, b) => b.intersectionRatio - a.intersectionRatio)[0];
      if (visible?.target.id) setActive(visible.target.id);
    },
    { rootMargin: '-35% 0px -55% 0px', threshold: [0, 0.2, 0.5] },
  );
  sections.forEach((section) => observer.observe(section));
}

function setupFaqAccordion(): void {
  const items = Array.from(document.querySelectorAll<HTMLDetailsElement>('.faq-list details'));
  items.forEach((item) => {
    item.addEventListener('toggle', () => {
      if (!item.open) return;
      items.forEach((other) => {
        if (other !== item) other.open = false;
      });
    });
  });
}

function setupChatTriggers(): void {
  document.addEventListener('click', (e) => {
    const trigger = (e.target as Element | null)?.closest?.('[data-open-chat]');
    if (!trigger) return;
    const smart = window.Smart;
    if (smart && typeof smart.open === 'function') {
      smart.open();
      return;
    }
    const applySection = document.querySelector<HTMLElement>('#apply');
    applySection?.scrollIntoView({ behavior: 'smooth', block: 'start' });
    window.setTimeout(() => {
      const firstInput = document.querySelector<HTMLInputElement>('#apply-form input[name="company"]');
      firstInput?.focus({ preventScroll: true });
    }, 450);
  });
}

export function initUi(): void {
  setupMobileMenu();
  setupNavHighlight();
  setupFaqAccordion();
  setupChatTriggers();
}

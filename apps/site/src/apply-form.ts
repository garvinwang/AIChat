import { ApplyConfig, submitApplication } from './api';

function setHidden(el: Element | null, hidden: boolean): void {
  if (!(el instanceof HTMLElement)) return;
  el.hidden = hidden;
}

function setText(selector: string, text: string): void {
  document.querySelectorAll<HTMLElement>(selector).forEach((el) => {
    el.textContent = text;
  });
}

function formatPrice(cents: number): string {
  const yuan = cents / 100;
  const text = Number.isInteger(yuan) ? yuan.toLocaleString('zh-CN') : yuan.toLocaleString('zh-CN', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  return `¥${text}/年`;
}

function unavailableReason(config: ApplyConfig | null, loadError: string): string {
  if (loadError) return '申请通道配置加载失败，请稍后刷新页面重试或联系平台客服。';
  if (!config) return '申请通道配置加载失败，请稍后刷新页面重试或联系平台客服。';
  if (!config.activationEnabled) return '客户开通通道当前尚未开放，请联系平台客服了解详情。';
  if (!config.applySiteKey) {
    return '平台尚未配置承载申请表单的官网站点，请联系平台管理员在「客户运营 → 平台设置」中完成配置。';
  }
  if (config.applySitePaused) return '申请服务当前已暂停，请稍后再试或联系平台客服。';
  if (!config.available) return '申请通道当前暂不可用，请稍后再试或联系平台客服。';
  return '';
}

function renderPricing(config: ApplyConfig): void {
  const trialEl = document.querySelector<HTMLElement>('[data-pricing-trial]');
  const daysEl = document.querySelector<HTMLElement>('[data-pricing-days]');
  const priceEl = document.querySelector<HTMLElement>('[data-pricing-price]');
  const genericEl = document.querySelector<HTMLElement>('[data-pricing-generic]');

  let shown = false;
  if (config.trialQuota > 0) {
    setText('[data-pricing-trial-count]', String(config.trialQuota));
    setHidden(trialEl, false);
    shown = true;
  }
  if (config.trialDays !== null && config.trialDays > 0) {
    setText('[data-pricing-days-text]', `${config.trialDays} 天`);
    setHidden(daysEl, false);
    shown = true;
  } else if (config.trialDays === null && config.trialQuota > 0) {
    setText('[data-pricing-days-text]', '不限');
    setHidden(daysEl, false);
  }
  if (config.annualPriceCents > 0) {
    setText('[data-pricing-price-text]', formatPrice(config.annualPriceCents));
    setHidden(priceEl, false);
    shown = true;
  }
  setHidden(genericEl, shown);
}

function renderProfile(config: ApplyConfig): void {
  if (config.servicePhone) {
    setText('[data-service-phone]', config.servicePhone);
    setText('[data-service-phone-foot]', `咨询热线：${config.servicePhone}`);
    setHidden(document.querySelector('[data-service-phone-wrap]'), false);
    setHidden(document.querySelector('[data-service-phone-foot]'), false);
  }
}

function renderBuildInfo(): void {
  const env = import.meta.env;
  const icp = String(env.VITE_ICP_NUMBER || '').trim();
  const entity = String(env.VITE_LEGAL_ENTITY || '').trim();
  if (icp) {
    setText('[data-icp]', icp);
    setHidden(document.querySelector('[data-icp]'), false);
  }
  if (entity) {
    setText('[data-legal-entity]', entity);
    setHidden(document.querySelector('[data-legal-entity]'), false);
  }
  const adminUrl = String(env.VITE_ADMIN_LOGIN_URL || '').trim();
  if (adminUrl) {
    document.querySelectorAll<HTMLAnchorElement>('[data-admin-login]').forEach((a) => {
      a.href = adminUrl;
    });
  }
}

export function initApplyForm(config: ApplyConfig | null, loadError = ''): void {
  renderBuildInfo();
  if (config) {
    renderProfile(config);
    renderPricing(config);
  }

  const form = document.querySelector<HTMLFormElement>('#apply-form');
  const statusEl = document.querySelector<HTMLElement>('#apply-status');
  const successEl = document.querySelector<HTMLElement>('#apply-success');
  const successText = document.querySelector<HTMLElement>('#apply-success-text');
  const againBtn = document.querySelector<HTMLButtonElement>('#apply-again');
  const submitBtn = document.querySelector<HTMLButtonElement>('#apply-submit');
  if (!form || !statusEl || !successEl || !successText || !againBtn || !submitBtn) return;

  const showStatus = (message: string, info = false) => {
    statusEl.textContent = message;
    statusEl.classList.toggle('info', info);
    statusEl.hidden = false;
  };

  const reason = unavailableReason(config, loadError);
  if (reason || !config?.applySiteKey) {
    form.querySelectorAll<HTMLInputElement>('input').forEach((input) => {
      input.disabled = true;
    });
    submitBtn.disabled = true;
    showStatus(reason || '申请通道当前暂不可用，请稍后再试或联系平台客服。', true);
  } else {
    const siteKey = config.applySiteKey;
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      if (submitBtn.disabled) return;
      statusEl.hidden = true;

      const formData = new FormData(form);
      const company = String(formData.get('company') || '');
      const siteName = String(formData.get('siteName') || '');
      const contactName = String(formData.get('contactName') || '');
      const phone = String(formData.get('phone') || '');

      submitBtn.disabled = true;
      const originalText = submitBtn.textContent || '提交申请';
      submitBtn.textContent = '正在提交…';
      try {
        const result = await submitApplication({
          siteKey,
          company,
          siteName,
          contactName,
          phone,
          sourceUrl: window.location.href,
        });
        successText.textContent = result.confirmText || config.applyConfirmText || '申请已提交，我们将尽快与您联系。';
        form.hidden = true;
        successEl.hidden = false;
      } catch (err) {
        showStatus(err instanceof Error ? err.message : '提交失败，请稍后重试');
      } finally {
        submitBtn.disabled = false;
        submitBtn.textContent = originalText;
      }
    });
  }

  againBtn.addEventListener('click', () => {
    form.reset();
    successEl.hidden = true;
    form.hidden = false;
    statusEl.hidden = true;
    form.querySelector<HTMLInputElement>('input[name="company"]')?.focus();
  });
}

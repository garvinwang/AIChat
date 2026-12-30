import { ApplyConfig, loadApplyConfig } from './api';
import { initApplyForm } from './apply-form';
import { initUi } from './ui';
import { loadWidget } from './widget-loader';

async function bootstrap(): Promise<void> {
  initUi();

  let config: ApplyConfig | null = null;
  let loadError = '';
  try {
    config = await loadApplyConfig();
  } catch {
    loadError = 'load_failed';
  }
  initApplyForm(config, loadError);

  if (config?.available && config.applySiteKey) {
    const siteKey = config.applySiteKey;
    void loadWidget(siteKey).then((ok) => {
      if (!ok) {
        document.documentElement.classList.add('widget-unavailable');
      }
    });
  }
}

void bootstrap();

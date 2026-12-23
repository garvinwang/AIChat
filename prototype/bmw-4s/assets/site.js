(function () {
  'use strict';

  function openChat() {
    try {
      if (window.OmniDesk && typeof window.OmniDesk.open === 'function') {
        window.OmniDesk.open();
      }
    } catch (err) {
      /* widget is not ready yet — ignore */
    }
  }

  function applyModelFilter(category) {
    var filters = document.querySelectorAll('[data-model-filter]');
    for (var i = 0; i < filters.length; i++) {
      filters[i].classList.toggle(
        'is-active',
        filters[i].getAttribute('data-model-filter') === category
      );
    }
    var cards = document.querySelectorAll('[data-model-card]');
    for (var j = 0; j < cards.length; j++) {
      var show =
        category === 'all' ||
        cards[j].getAttribute('data-model-category') === category;
      cards[j].classList.toggle('is-hidden', !show);
    }
  }

  function openModelFromHash() {
    var match = /^#\/models\/([a-z0-9-]+)$/.exec(window.location.hash || '');
    if (!match) return;
    var card = document.querySelector(
      '[data-model-card][data-model-id="' + match[1] + '"]'
    );
    if (!card) return;
    if (card.classList.contains('is-hidden')) applyModelFilter('all');
    var detail = card.querySelector('[data-model-detail]');
    if (detail && 'open' in detail) detail.open = true;
    if (typeof card.scrollIntoView === 'function') {
      card.scrollIntoView({ behavior: 'smooth', block: 'center' });
    }
  }

  document.addEventListener('click', function (event) {
    var target = event.target;
    if (!target || typeof target.closest !== 'function') return;

    if (target.closest('[data-open-chat]')) {
      event.preventDefault();
      openChat();
      return;
    }

    var navToggle = target.closest('[data-nav-toggle]');
    if (navToggle) {
      var open = document.body.classList.toggle('nav-open');
      navToggle.setAttribute('aria-expanded', open ? 'true' : 'false');
      return;
    }

    var modelFilter = target.closest('[data-model-filter]');
    if (modelFilter) {
      applyModelFilter(modelFilter.getAttribute('data-model-filter'));
    }
  });

  window.addEventListener('hashchange', openModelFromHash);
  openModelFromHash();
})();

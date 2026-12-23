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

  function applyFaqFilter() {
    var items = document.querySelectorAll('[data-faq-item]');
    if (!items.length) return;
    var active = document.querySelector('[data-faq-category-filter].is-active');
    var category = active ? active.getAttribute('data-faq-category-filter') : 'all';
    var input = document.querySelector('[data-faq-search]');
    var query = input ? input.value.trim().toLowerCase() : '';
    var visible = 0;
    for (var i = 0; i < items.length; i++) {
      var item = items[i];
      var itemCategory = item.getAttribute('data-faq-category') || '';
      var text = (item.textContent || '').toLowerCase();
      var show =
        (category === 'all' || itemCategory === category) &&
        (!query || text.indexOf(query) !== -1);
      item.classList.toggle('is-hidden', !show);
      if (show) visible++;
    }
    var empty = document.querySelector('[data-faq-empty]');
    if (empty) empty.classList.toggle('is-hidden', visible > 0);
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
      return;
    }

    var faqFilter = target.closest('[data-faq-category-filter]');
    if (faqFilter) {
      var allFilters = document.querySelectorAll('[data-faq-category-filter]');
      for (var i = 0; i < allFilters.length; i++) {
        allFilters[i].classList.toggle('is-active', allFilters[i] === faqFilter);
      }
      applyFaqFilter();
    }
  });

  document.addEventListener('input', function (event) {
    var target = event.target;
    if (target && typeof target.matches === 'function' && target.matches('[data-faq-search]')) {
      applyFaqFilter();
    }
  });

  window.addEventListener('hashchange', openModelFromHash);
  openModelFromHash();
})();

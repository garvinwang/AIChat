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
    }
  });
})();

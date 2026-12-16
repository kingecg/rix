// Small demo script served by RIX as a static asset.
// It is intentionally long enough to be compressed by the gzip filter.
(function () {
  'use strict';

  function describeCapabilities() {
    var features = [
      'HTTP/1.1 and HTTP/2',
      'TLS with SNI',
      'gzip compression',
      'ETag and Range requests',
      'reverse proxy and load balancing'
    ];
    return features.join(', ');
  }

  function render() {
    var target = document.getElementById('js');
    if (!target) {
      return;
    }
    target.textContent = 'JavaScript enabled. RIX supports: ' + describeCapabilities() + '.';
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', render);
  } else {
    render();
  }
})();

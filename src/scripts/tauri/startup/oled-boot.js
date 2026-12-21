// Restore the device-local appearance before the application modules load,
// and keep CSP-safe forms/button-anchors free of unintended native navigation.
(function () {
    try {
        if (localStorage.getItem('tauritavern:oled_background') !== null) {
            document.documentElement.classList.add('tt-oled-background');
        }
    } catch (error) {
        console.warn('Could not restore OLED background setting:', error);
    }

    // Forms migrated off `action="javascript:void(null);"` perform fetch/FormData submission
    // in JS handlers that do not always call preventDefault() (e.g. #form_create).
    document.addEventListener('submit', function (event) {
        const target = event.target;
        if (target instanceof HTMLFormElement && target.hasAttribute('data-tt-no-native-submit')) {
            event.preventDefault();
        }
    });

    // Preserve keyboard activation on role="button" anchors migrated off `href="javascript:void(0);"`.
    document.addEventListener('keydown', function (event) {
        if (event.key !== 'Enter' && event.key !== ' ') {
            return;
        }
        const target = event.target;
        if (target instanceof HTMLAnchorElement && target.getAttribute('role') === 'button' && !target.hasAttribute('href')) {
            event.preventDefault();
            target.click();
        }
    });
})();

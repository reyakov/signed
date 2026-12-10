async function init() {
    const loadingEl = document.getElementById('loading');

    try {
        // Loose glue under public/: vite must leave this import alone, the web workers
        // load the same file by URL.
        const wasm = await import(/* @vite-ignore */ `${import.meta.env.BASE_URL}wasm/signed_web.js`);
        await wasm.default();

        // Open the persistent nostr database before the app starts
        await wasm.open_database();

        await wasm.run();

        // Hide the loading overlay once GPUI has mounted its canvas
        await new Promise((resolve) => {
            if (document.querySelector('canvas')) {
                resolve();
                return;
            }

            const observer = new MutationObserver(() => {
                if (document.querySelector('canvas')) {
                    observer.disconnect();
                    resolve();
                }
            });
            observer.observe(document.body, { childList: true });
        });

        loadingEl.remove();
    } catch (error) {
        console.error('Failed to initialize:', error);

        if (loadingEl) {
            loadingEl.innerHTML = `
          <div class="error">
            <h2>Failed to load the application</h2>
            <p>${error.message || error}</p>
            <p style="margin-top: 10px; font-size: 14px;">
              Please check the console for more details.
            </p>
          </div>
        `;
        }
    }
}

init();

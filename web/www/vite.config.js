import { defineConfig } from "vite";

// WebAssembly threads only exist on a cross-origin-isolated page.
const isolation = {
    "Cross-Origin-Embedder-Policy": "require-corp",
    "Cross-Origin-Opener-Policy": "same-origin",
};

export default defineConfig({
    build: {
        target: "esnext",
        sourcemap: false,
    },
    server: {
        port: 3000,
        headers: isolation,
    },
    preview: {
        headers: isolation,
    },
});

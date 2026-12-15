import { defineConfig } from "vite";

export default defineConfig({
  root: "ui",
  publicDir: "public",
  build: {
    outDir: "../dist-ui",
    emptyOutDir: true,
    target: "es2022",
    chunkSizeWarningLimit: 5000,
  },
  server: {
    port: 1421,
    strictPort: true,
  },
});

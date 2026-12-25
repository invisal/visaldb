import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// `pnpm dev` sends /api to a running server, whose admin pages are at 5480 by default.
const server = process.env.VISALDB_ADMIN ?? "http://127.0.0.1:5480";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  build: {
    // Served from the binary of the server, on a page that is opened now and then: about 260 kB
    // gzipped, mostly React and Base UI, is fine. CodeMirror is a chunk of its own.
    chunkSizeWarningLimit: 900,
  },
  server: {
    proxy: { "/api": server },
  },
});

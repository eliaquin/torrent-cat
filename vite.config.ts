import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
export default defineConfig({
  plugins: [react()],
  // Match the WebKit version available on the minimum supported macOS release.
  build: { target: "safari16" },
  server: { port: 1420, strictPort: true },
  clearScreen: false,
});

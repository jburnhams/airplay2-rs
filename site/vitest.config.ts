import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";
import { loadMatrix } from "./matrix.ts";

export default defineConfig({
  plugins: [react()],
  define: { __MATRIX__: JSON.stringify(loadMatrix()) },
  test: { environment: "jsdom", globals: true, setupFiles: ["./tests/setup.ts"] },
});

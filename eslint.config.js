import js from "@eslint/js";
import globals from "globals";

// Check-only: la CI lance `eslint` sans `--fix`, une erreur JS bloque avant la release.
export default [
  {
    ignores: ["dist/**", "node_modules/**", "src-tauri/target/**"],
  },
  js.configs.recommended,
  {
    files: ["src/**/*.{js,mjs}"],
    languageOptions: {
      ecmaVersion: "latest",
      sourceType: "module",
      globals: globals.browser,
    },
  },
  {
    files: ["scripts/**/*.{js,mjs}", "*.{js,mjs}"],
    languageOptions: {
      ecmaVersion: "latest",
      // ESM: pas de require/module/__dirname, même si Node les fournit en CJS.
      globals: globals.nodeBuiltin,
    },
  },
  {
    files: ["scripts/**/*.cjs", "*.cjs"],
    languageOptions: {
      ecmaVersion: "latest",
      // Défaut ESLint: .cjs est en commonjs; les globals CJS sont légitimes ici.
      globals: globals.node,
    },
  },
  {
    rules: {
      // Les `catch {}` volontaires sont nombreux dans les meilleurs-efforts réseau.
      "no-empty": ["error", { allowEmptyCatch: true }],
      "no-unused-vars": [
        "error",
        {
          argsIgnorePattern: "^_",
          caughtErrorsIgnorePattern: "^_",
          varsIgnorePattern: "^_",
        },
      ],
    },
  },
];

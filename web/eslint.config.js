import js from '@eslint/js';
import { defineConfig, globalIgnores } from 'eslint/config';
import reactHooks from 'eslint-plugin-react-hooks';
import globals from 'globals';
import tseslint from 'typescript-eslint';

export default defineConfig([
  globalIgnores(['dist/**', 'dist-mock/**', 'node_modules/**', 'smoke/dist/**', 'src/mock/generated/**', 'test/dist/**']),
  js.configs.recommended,
  tseslint.configs.recommended,
  reactHooks.configs.flat.recommended,
  {
    rules: {
      '@typescript-eslint/no-unused-vars': [
        'error',
        {
          argsIgnorePattern: '^_',
          caughtErrorsIgnorePattern: '^_',
          ignoreRestSiblings: true,
          varsIgnorePattern: '^_',
        },
      ],
    },
  },
  { files: ['public/theme.js'], languageOptions: { globals: { ...globals.browser } } },
  { files: ['src/**/*.{ts,tsx}'], languageOptions: { globals: { ...globals.browser } } },
  {
    files: [
      'e2e/**/*.mjs',
      'eslint.config.js',
      'scripts/**/*.mjs',
      'smoke/**/*.{mjs,ts,tsx}',
      'smoke/vite.config.ts',
      'test/**/*.{mjs,ts}',
      'test/vite.config.ts',
      'vite.config.ts',
    ],
    languageOptions: { globals: { ...globals.browser, ...globals.node } },
  },
  // The type-aware rules whose findings are code that misbehaves at run time, such as a promise that nothing awaits or
  // catches. The parser reads each file through the project that type checks it, since the files under smoke and test
  // stand in tsconfig.test.json and the others in tsconfig.json.
  {
    files: ['api-reference/**/*.ts', 'smoke/**/*.{ts,tsx}', 'src/**/*.{ts,tsx}', 'test/**/*.ts'],
    languageOptions: {
      parserOptions: { project: ['./tsconfig.json', './tsconfig.test.json'], tsconfigRootDir: import.meta.dirname },
    },
    rules: {
      '@typescript-eslint/await-thenable': 'error',
      '@typescript-eslint/no-array-delete': 'error',
      '@typescript-eslint/no-floating-promises': 'error',
      '@typescript-eslint/no-for-in-array': 'error',
      '@typescript-eslint/no-implied-eval': 'error',
      '@typescript-eslint/no-misused-promises': 'error',
      '@typescript-eslint/no-unsafe-unary-minus': 'error',
      '@typescript-eslint/require-array-sort-compare': 'error',
      '@typescript-eslint/restrict-plus-operands': 'error',
      '@typescript-eslint/restrict-template-expressions': 'error',
      '@typescript-eslint/return-await': 'error',
    },
  },
]);

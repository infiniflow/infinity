import nextCoreWebVitals from 'eslint-config-next/core-web-vitals';
import nextTypescript from 'eslint-config-next/typescript';

export default [
  ...nextCoreWebVitals,
  ...nextTypescript,
  {
    ignores: ['copy.js', '.next/**', 'node_modules/**']
  },
  {
    files: ['next.config.js', 'tailwind.config.ts', '.lintstagedrc.js'],
    rules: {
      '@typescript-eslint/no-require-imports': 'off'
    }
  },
  {
    rules: {
      'react-hooks/set-state-in-effect': 'off'
    }
  }
];

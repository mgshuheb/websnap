import { createRequire } from 'node:module'

const ws = createRequire(import.meta.url)('./index.js')

export const {
  pack,
  inspect,
  verify,
  restore,
  diff,
  exportBundle,
  importBundle,
  push,
  deploy,
  pull,
  sync,
  distribute,
  rollback,
  current,
  tag,
  history,
  gc,
  generateKey,
  publicKey,
  version,
  WebSnapError,
  packArtifact,
  nodeAdapter,
} = ws
export default ws

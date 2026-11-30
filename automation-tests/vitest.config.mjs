import { createRequire } from 'node:module'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const source = process.cwd()
const suite = dirname(fileURLToPath(import.meta.url))
const local = createRequire(join(source, 'package.json'))
const project = local('./package.json')
const frontend = project.name === 'al1s-platform-frontend'
const plugins = []
if (frontend) {
  const { default: vue } = await import(pathToFileURL(local.resolve('@vitejs/plugin-vue')).href)
  plugins.push(vue())
}

export default {
  root: source,
  plugins,
  resolve: {
    alias: { '@product': join(source, 'src') },
    dedupe: [...Object.keys(project.dependencies), ...Object.keys(project.devDependencies)],
  },
  server: { fs: { allow: [source, suite] } },
  test: { environment: frontend ? 'happy-dom' : 'node' },
}

import DefaultTheme from 'vitepress/theme'
import DemoClip from './DemoClip.vue'
import HomePage from './HomePage.vue'

export default {
  extends: DefaultTheme,
  enhanceApp({ app }) {
    app.component('HomePage', HomePage) // docs/index.md
    app.component('DemoClip', DemoClip) // docs/guide/features.md
  },
}

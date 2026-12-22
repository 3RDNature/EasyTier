import { describe, expect, it } from 'vitest'
import { mount } from '@vue/test-utils'
import PrimeVue from 'primevue/config'
import Tooltip from 'primevue/tooltip'
import { createI18n } from 'vue-i18n'
import Config from '../src/components/Config.vue'
import ZoneRouteEditor from '../src/components/ZoneRouteEditor.vue'
import { DEFAULT_NETWORK_CONFIG, toBackendNetworkConfig } from '../src/types/network'
import en from '../src/locales/en.yaml'
import cn from '../src/locales/cn.yaml'

const i18n = createI18n({
  legacy: false,
  locale: 'en',
  messages: { en, cn },
})

describe('Config.vue zone routing configuration', () => {
  it('edits node zone and cross-zone relay rules and serializes to backend JSON', async () => {
    const config = DEFAULT_NETWORK_CONFIG()
    config.zone = 'cn'
    config.zone_routes = [
      {
        from: 'cn',
        to: 'hk',
        relays: ['opt-hk-1', 'opt-hk-2'],
        bidirectional: true,
        strict: true,
      },
    ]

    const wrapper = mount(Config, {
      props: {
        curNetwork: config,
      },
      global: {
        plugins: [PrimeVue, i18n],
        directives: { tooltip: Tooltip },
      },
    })

    // Expand the Zone Routing panel
    const panelHeaders = wrapper.findAll('.p-panel-header')
    const zonePanelHeader = panelHeaders.find((el) => el.text().includes('Zone Routing'))
    expect(zonePanelHeader).toBeTruthy()
    await zonePanelHeader!.find('button').trigger('click')

    const zoneInput = wrapper.find('#node_zone')
    expect(zoneInput.exists()).toBe(true)
    expect((zoneInput.element as HTMLInputElement).value).toBe('cn')

    // Update zone & relays
    await zoneInput.setValue('hk')
    const relaysInput = wrapper.find('#zone_route_relays_0')
    expect((relaysInput.element as HTMLInputElement).value).toBe('opt-hk-1, opt-hk-2')
    await relaysInput.setValue('opt-hk-main, ')
    expect((relaysInput.element as HTMLInputElement).value).toBe('opt-hk-main, ')
    await relaysInput.setValue('opt-hk-main, opt-hk-bak')

    const backend = toBackendNetworkConfig(config)
    expect(backend.zone).toBe('hk')
    expect(backend.zone_routes).toEqual([
      {
        from: 'cn',
        to: 'hk',
        relays: ['opt-hk-main', 'opt-hk-bak'],
        bidirectional: true,
        strict: true,
      },
    ])
  })

  it('adds and toggles rules, then discards draft text when switching networks', async () => {
    const config = DEFAULT_NETWORK_CONFIG()
    const wrapper = mount(Config, {
      props: { curNetwork: config },
      global: { plugins: [PrimeVue, i18n], directives: { tooltip: Tooltip } },
    })
    const header = wrapper.findAll('.p-panel-header').find(el => el.text().includes('Zone Routing'))!
    await header.get('button').trigger('click')
    const editor = wrapper.getComponent(ZoneRouteEditor)
    await editor.get('button').trigger('click')
    await wrapper.get('#zone_route_from_0').setValue(' cn ')
    await wrapper.get('#zone_route_to_0').setValue('hk')
    const bidir = wrapper.get<HTMLInputElement>('#zone_route_bidir_0')
    const strict = wrapper.get<HTMLInputElement>('#zone_route_strict_0')
    expect(bidir.element.checked).toBe(true)
    expect(strict.element.checked).toBe(true)
    await bidir.setValue(false)
    await strict.setValue(false)
    await wrapper.get('#zone_route_relays_0').setValue('primary, , backup, ')
    expect(toBackendNetworkConfig(config).zone_routes).toEqual([{
      from: 'cn', to: 'hk', relays: ['primary', 'backup'], bidirectional: false, strict: false,
    }])

    const other = DEFAULT_NETWORK_CONFIG()
    other.zone_routes = [{ from: 'us', to: 'jp', relays: ['other'] }]
    await wrapper.setProps({ curNetwork: other })
    expect(wrapper.get<HTMLInputElement>('#zone_route_relays_0').element.value).toBe('other')
    expect(wrapper.get<HTMLInputElement>('#zone_route_strict_0').element.checked).toBe(true)
    await editor.get('button[aria-label="Delete"]').trigger('click')
    expect(other.zone_routes).toEqual([])
  })
})

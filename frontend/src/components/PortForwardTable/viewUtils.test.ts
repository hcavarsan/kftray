import { describe, expect, it } from 'vitest'

import { makeConfig } from '@/components/Main/testFixtures'

import {
  configMatchesSearch,
  toggleFilterAny,
  toggleFilterValue,
  visibleSelection,
} from './viewUtils'

describe('configMatchesSearch', () => {
  const config = {
    ...makeConfig(1),
    alias: 'api-prod',
    service: 'orders',
    namespace: 'shop',
    remote_port: 9090,
  }

  it.each(['Orders', 'shop', '9090', 'api-prod'])(
    'finds a forward by %s',
    search => {
      expect(configMatchesSearch(config, search)).toBe(true)
    },
  )

  it('hides a forward no field matches', () => {
    expect(configMatchesSearch(config, 'billing')).toBe(false)
  })
})

describe('visibleSelection', () => {
  it('drops selected configs that the search or a filter hides', () => {
    const hidden = makeConfig(1)
    const visible = [makeConfig(2), makeConfig(3)]

    expect(visibleSelection(visible, [hidden])).toEqual([])
    expect(visibleSelection(visible, [hidden, makeConfig(3)])).toEqual([
      visible[1],
    ])
  })
})

describe('toggleFilterValue', () => {
  it('drops the filter when its last value is unticked', () => {
    const filters = [
      { field: 'context', values: ['prod'] },
      { field: 'tag:team', values: ['core'] },
    ]

    expect(toggleFilterValue(filters, 'tag:team', 'core')).toEqual([
      { field: 'context', values: ['prod'] },
    ])
  })
})

describe('toggleFilterAny', () => {
  it('turns a filter with picked values into any value', () => {
    const filters = [{ field: 'tag:team', values: ['core'] }]

    expect(toggleFilterAny(filters, 'tag:team')).toEqual([
      { field: 'tag:team', values: [] },
    ])
  })

  it('clears the any value filter on a second click', () => {
    expect(
      toggleFilterAny([{ field: 'tag:team', values: [] }], 'tag:team'),
    ).toEqual([])
  })
})

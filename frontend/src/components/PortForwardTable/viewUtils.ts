import { sshProviderInfo } from '@/components/PortForwardTable/GroupAccordion/PortForwardRow/statusInfo'
import type { Config, ViewCondition } from '@/types'

const FIELD_LABELS: Record<string, string> = {
  context: 'Context',
  namespace: 'Namespace',
  kubeconfig: 'Kubeconfig',
  workload_type: 'Workload type',
  protocol: 'Protocol',
}

export const isTagField = (field: string) => field.startsWith('tag:')

export const fieldLabel = (field: string) =>
  isTagField(field) ? `Tag: ${field.slice(4)}` : (FIELD_LABELS[field] ?? field)

export const toggleFilterValue = (
  filters: ViewCondition[],
  field: string,
  value: string,
): ViewCondition[] => {
  const values = filters.find(c => c.field === field)?.values ?? []
  const nextValues = values.includes(value)
    ? values.filter(v => v !== value)
    : [...values, value]
  const rest = filters.filter(c => c.field !== field)

  return nextValues.length ? [...rest, { field, values: nextValues }] : rest
}

export const toggleFilterAny = (
  filters: ViewCondition[],
  field: string,
): ViewCondition[] => {
  const current = filters.find(c => c.field === field)
  const rest = filters.filter(c => c.field !== field)

  return current?.values.length === 0 ? rest : [...rest, { field, values: [] }]
}

export const visibleSelection = (
  configs: Config[],
  selectedConfigs: Config[],
): Config[] => {
  const selectedIds = new Set(selectedConfigs.map(config => config.id))

  return configs.filter(config => selectedIds.has(config.id))
}

export const configMatchesSearch = (config: Config, search: string) => {
  const searchLower = search.toLowerCase()
  const matches = (value: string | number | undefined) =>
    String(value ?? '')
      .toLowerCase()
      .includes(searchLower)

  return (
    matches(config.alias) ||
    matches(config.context) ||
    matches(config.service) ||
    matches(config.namespace) ||
    matches(config.remote_port) ||
    ((config.workload_type === 'proxy' ||
      config.workload_type === 'ssh-port-forward') &&
      matches(config.remote_address)) ||
    (config.workload_type === 'ssh-port-forward' &&
      matches(sshProviderInfo(config.ssh_provider).summary)) ||
    matches(config.local_port) ||
    Object.entries(config.tags ?? {}).some(([key, value]) =>
      matches(`${key}=${value}`),
    )
  )
}

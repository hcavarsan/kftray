import { Info } from 'lucide-react'

import { Badge, Flex, Grid, Stack, Text } from '@chakra-ui/react'

import { Checkbox } from '@/components/ui/checkbox'
import { selectStyles } from '@/components/ui/select-styles'
import { Tooltip } from '@/components/ui/tooltip'
import type { WorkloadType } from '@/types'

import { Field, FieldCreatableSelect, FieldSelect, TextField } from './Field'
import { SSH_PROVIDERS } from './ssh/providers'
import type { ConfigDraft, StringOption } from './types'
import { fetchErrorText } from './utils'

interface WorkloadOption extends StringOption {
  beta?: boolean
  value: WorkloadType
}

const workloadTypeOptions: WorkloadOption[] = [
  { value: 'service', label: 'Service' },
  { value: 'pod', label: 'Pod' },
  { value: 'proxy', label: 'Proxy' },
  { value: 'expose', label: 'Expose' },
  { value: 'ssh-port-forward', label: 'SSH port forward', beta: true },
]

function ErrorText({ error, label }: { error: unknown; label: string }) {
  return error ? (
    <Text color='danger.fg' fontSize='xs'>
      {fetchErrorText(label, error)}
    </Text>
  ) : null
}

interface NamedResourceQuery {
  data?: { name: string }[]
  error: unknown
  isLoading: boolean
}

interface CommonFieldsProps {
  contextQuery: NamedResourceQuery
  draft: ConfigDraft
  errors: Record<string, string>
  namespaceQuery: NamedResourceQuery
  onContextFocusChange: (focused: boolean) => void
  onUpdate: (update: Partial<ConfigDraft>) => void
}

export function CommonFields({
  contextQuery,
  draft,
  errors,
  namespaceQuery,
  onContextFocusChange,
  onUpdate,
}: CommonFieldsProps) {
  const workloadType = draft.workload_type
  const isSsh = workloadType === 'ssh-port-forward'

  return (
    <>
      <Grid templateColumns='repeat(2, 1fr)' gap={3}>
        <Stack gap={1.5}>
          <TextField
            data-testid='config-alias'
            error={workloadType === 'expose' ? errors.alias : undefined}
            hint={
              workloadType === 'expose' ? (
                <Tooltip
                  content={
                    draft.exposure_type === 'public'
                      ? 'Full domain for public access (e.g., myapp.example.com). The Kubernetes service will be named using the first part before the dot (e.g., "myapp").'
                      : `Service name in cluster (accessible as ${draft.alias || 'name'}.${draft.namespace || 'namespace'}.svc.cluster.local)`
                  }
                >
                  <span
                    style={{ display: 'inline-flex', alignItems: 'center' }}
                  >
                    <Info size={10} color='var(--chakra-colors-fg-subtle)' />
                  </span>
                </Tooltip>
              ) : undefined
            }
            label={workloadType === 'expose' ? 'Domain *' : 'Alias'}
            name='alias'
            onChange={alias => onUpdate({ alias })}
            placeholder={
              workloadType === 'expose'
                ? draft.exposure_type === 'public'
                  ? 'myapp.example.com'
                  : 'my-service'
                : ''
            }
            value={draft.alias ?? ''}
          />
          {workloadType !== 'expose' && (
            <Checkbox
              checked={draft.domain_enabled ?? false}
              onCheckedChange={event =>
                onUpdate({ domain_enabled: event.checked === true })
              }
              size='xs'
            >
              <Text color='fg.muted' fontSize='xs'>
                Enable alias as domain
              </Text>
            </Checkbox>
          )}
        </Stack>
        {!isSsh && (
          <Field
            data-testid='config-context'
            error={errors.context}
            label='Context *'
          >
            <FieldSelect<StringOption>
              isLoading={contextQuery.isLoading}
              onBlur={() => onContextFocusChange(false)}
              onChange={option => onUpdate({ context: option?.value ?? '' })}
              onFocus={() => onContextFocusChange(true)}
              options={(contextQuery.data ?? []).map(({ name }) => ({
                label: name,
                value: name,
              }))}
              styles={selectStyles<StringOption>()}
              value={
                draft.context
                  ? { label: draft.context, value: draft.context }
                  : null
              }
            />
            <ErrorText
              error={contextQuery.error}
              label='Error fetching contexts'
            />
          </Field>
        )}
      </Grid>
      <Grid templateColumns='repeat(2, 1fr)' gap={3}>
        <Field
          data-testid='config-workload-type'
          error={errors.workload_type}
          label='Workload Type'
        >
          <FieldSelect<WorkloadOption>
            formatOptionLabel={({ beta, label }) => (
              <Flex align='center' gap={1.5}>
                {label}
                {beta && (
                  <Badge size='xs' colorPalette='blue' variant='subtle'>
                    Beta
                  </Badge>
                )}
              </Flex>
            )}
            onChange={option =>
              onUpdate({
                exposure_type:
                  option?.value === 'expose'
                    ? (draft.exposure_type ?? 'cluster')
                    : draft.exposure_type,
                protocol:
                  option?.value === 'expose' ||
                  option?.value === 'ssh-port-forward'
                    ? 'tcp'
                    : draft.protocol,
                ssh_provider:
                  option?.value === 'ssh-port-forward'
                    ? (draft.ssh_provider ??
                      SSH_PROVIDERS['gcp-bastion'].empty())
                    : undefined,
                workload_type: option?.value,
              })
            }
            options={workloadTypeOptions}
            styles={selectStyles<WorkloadOption>()}
            value={
              workloadTypeOptions.find(
                option => option.value === workloadType,
              ) ?? null
            }
          />
        </Field>
        {!isSsh && (
          <Field
            data-testid='config-namespace'
            error={errors.namespace}
            label='Namespace *'
          >
            <FieldCreatableSelect<StringOption>
              formatCreateLabel={value => `Use "${value}"`}
              isLoading={namespaceQuery.isLoading}
              noOptionsMessage={() =>
                namespaceQuery.error
                  ? 'Type namespace name manually'
                  : 'No namespaces found'
              }
              onChange={option => onUpdate({ namespace: option?.value ?? '' })}
              options={(namespaceQuery.data ?? []).map(({ name }) => ({
                label: name,
                value: name,
              }))}
              styles={selectStyles<StringOption>()}
              value={
                draft.namespace
                  ? { label: draft.namespace, value: draft.namespace }
                  : null
              }
            />
            <ErrorText
              error={namespaceQuery.error}
              label='Error fetching namespaces'
            />
          </Field>
        )}
      </Grid>
    </>
  )
}

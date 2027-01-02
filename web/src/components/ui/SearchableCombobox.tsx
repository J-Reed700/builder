import { useMemo, useState, type ReactNode } from 'react';
import { Command } from 'cmdk';
import { Check, ChevronDown, Plus, Search } from 'lucide-react';
import type { ModelSource } from '../../lib/types';
import { Badge, ModelProvenanceBadge, type BadgeVariant } from './Badge';
import { cn, formatContextWindow } from './cn';
import { Popover, PopoverContent, PopoverTrigger } from './Popover';

export interface ComboboxOption {
  value: string;
  label: string;
  subtitle?: string;
  group?: string;
  contextWindow?: number | null;
  badge?: string;
  badgeVariant?: BadgeVariant;
  icon?: ReactNode;
  keywords?: string[];
  disabled?: boolean;
}

export interface SearchableComboboxProps {
  value: string;
  onValueChange: (value: string) => void;
  options: ComboboxOption[];
  placeholder?: string;
  searchPlaceholder?: string;
  emptyText?: string;
  provenance?: {
    source: ModelSource;
    count?: number;
  };
  allowCustomValue?: boolean;
  customValueLabel?: (query: string) => string;
  triggerIcon?: ReactNode;
  headerExtra?: ReactNode;
  footerExtra?: ReactNode;
  size?: 'xs' | 'sm' | 'md';
  align?: 'start' | 'center' | 'end';
  popoverWidthClass?: string;
  triggerClassName?: string;
  disabled?: boolean;
  ariaLabel?: string;
  onOpenChange?: (open: boolean) => void;
}

const TRIGGER_SIZES = {
  xs: 'h-6.5 px-2 text-xs rounded-md gap-1.5',
  sm: 'h-7.5 px-2.5 text-xs rounded-lg gap-1.5',
  md: 'h-8.5 px-3 text-[13px] rounded-lg gap-2',
};

export function SearchableCombobox({
  value,
  onValueChange,
  options,
  placeholder = 'Select…',
  searchPlaceholder = 'Search…',
  emptyText = 'No matching results.',
  provenance,
  allowCustomValue = false,
  customValueLabel,
  triggerIcon,
  headerExtra,
  footerExtra,
  size = 'sm',
  align = 'start',
  popoverWidthClass = 'w-[21rem]',
  triggerClassName,
  disabled = false,
  ariaLabel,
  onOpenChange,
}: SearchableComboboxProps) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');

  const selected = useMemo(
    () => options.find((opt) => opt.value === value),
    [options, value],
  );

  const grouped = useMemo(() => {
    const map = new Map<string, ComboboxOption[]>();
    for (const opt of options) {
      const key = opt.group ?? '';
      const list = map.get(key);
      if (list) list.push(opt);
      else map.set(key, [opt]);
    }
    return Array.from(map.entries());
  }, [options]);

  const trimmedQuery = query.trim();
  const exactExists = useMemo(
    () =>
      trimmedQuery.length > 0 &&
      options.some(
        (o) =>
          o.value.toLowerCase() === trimmedQuery.toLowerCase() ||
          o.label.toLowerCase() === trimmedQuery.toLowerCase(),
      ),
    [options, trimmedQuery],
  );

  const handleSelect = (nextValue: string) => {
    onValueChange(nextValue);
    setOpen(false);
    setQuery('');
  };

  const selectedCtx = formatContextWindow(selected?.contextWindow);

  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        onOpenChange?.(next);
        if (!next) setQuery('');
      }}
    >
      <PopoverTrigger asChild>
        <button
          type="button"
          role="combobox"
          aria-expanded={open}
          aria-label={ariaLabel}
          disabled={disabled}
          className={cn(
            'inline-flex max-w-full cursor-pointer items-center justify-between border border-line bg-raised text-ink shadow-studio-sm transition-all duration-150 select-none hover:border-line-strong hover:bg-hover disabled:pointer-events-none disabled:opacity-45',
            TRIGGER_SIZES[size],
            open && 'border-accent/60 ring-2 ring-accent-ring',
            triggerClassName,
          )}
        >
          <span className="flex min-w-0 items-center gap-1.5">
            {triggerIcon && (
              <span className="shrink-0 text-muted">{triggerIcon}</span>
            )}
            {provenance && (
              <span
                className={cn(
                  'h-1.5 w-1.5 shrink-0 rounded-full',
                  provenance.source === 'server' ? 'bg-green' : 'bg-amber',
                )}
                title={
                  provenance.source === 'server'
                    ? 'Live from server'
                    : 'No model list from the server'
                }
              />
            )}
            <span
              className={cn(
                'truncate font-medium',
                !selected && !value && 'text-muted font-normal',
              )}
            >
              {selected ? selected.label : value || placeholder}
            </span>
            {selectedCtx && (
              <span className="hidden shrink-0 rounded bg-surface px-1.5 py-0.5 font-mono text-[10px] text-muted tabular-nums sm:inline-block">
                {selectedCtx}
              </span>
            )}
          </span>
          <ChevronDown
            className={cn(
              'h-3.5 w-3.5 shrink-0 text-muted transition-transform duration-150',
              open && 'rotate-180 text-ink',
            )}
          />
        </button>
      </PopoverTrigger>

      <PopoverContent
        align={align}
        className={cn('p-0 overflow-hidden', popoverWidthClass)}
      >
        <Command
          label={searchPlaceholder}
          loop
          filter={(itemValue, search, keywords) => {
            const needle = search.trim().toLowerCase();
            if (!needle) return 1;
            const hay = [itemValue, ...(keywords ?? [])]
              .join(' ')
              .toLowerCase();
            if (hay.startsWith(needle)) return 1;
            if (hay.includes(needle)) return 0.85;
            // Fuzzy subsequence match for Linear/Raycast-grade speed
            let qi = 0;
            for (let i = 0; i < hay.length && qi < needle.length; i += 1) {
              if (hay[i] === needle[qi]) qi += 1;
            }
            return qi === needle.length ? 0.55 : 0;
          }}
          className="flex flex-col"
        >
          {(provenance || headerExtra) && (
            <div className="flex items-center justify-between gap-2 border-b border-line bg-bg-subtle/70 px-3 py-1.5">
              {provenance ? (
                <ModelProvenanceBadge
                  source={provenance.source}
                  count={provenance.count ?? options.length}
                  compact
                />
              ) : (
                <span />
              )}
              {headerExtra}
            </div>
          )}

          <div className="flex items-center gap-2 border-b border-line px-2.5 py-2">
            <Search className="h-3.5 w-3.5 shrink-0 text-muted" />
            <Command.Input
              value={query}
              onValueChange={setQuery}
              placeholder={searchPlaceholder}
              className="w-full bg-transparent text-xs text-ink placeholder:text-faint focus:outline-none"
            />
          </div>

          <Command.List className="max-h-64 overflow-y-auto p-1">
            <Command.Empty className="px-3 py-6 text-center text-xs text-muted">
              {emptyText}
            </Command.Empty>

            {grouped.map(([groupName, items]) => {
              const renderedItems = items.map((opt) => {
                const isSelected = opt.value === value;
                const ctxText = formatContextWindow(opt.contextWindow);
                return (
                  <Command.Item
                    key={opt.value}
                    value={opt.value}
                    keywords={[
                      opt.label,
                      opt.subtitle ?? '',
                      ...(opt.keywords ?? []),
                    ]}
                    disabled={opt.disabled}
                    onSelect={() => handleSelect(opt.value)}
                    className="flex items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-xs"
                  >
                    <div className="flex min-w-0 items-center gap-2">
                      {opt.icon ? (
                        <span className="shrink-0 text-muted">{opt.icon}</span>
                      ) : (
                        <Check
                          className={cn(
                            'h-3.5 w-3.5 shrink-0 text-accent transition-opacity',
                            isSelected ? 'opacity-100' : 'opacity-0',
                          )}
                        />
                      )}
                      <div className="min-w-0">
                        <div className="truncate font-medium text-ink">
                          {opt.label}
                        </div>
                        {opt.subtitle && (
                          <div className="truncate font-mono text-[10.5px] text-muted">
                            {opt.subtitle}
                          </div>
                        )}
                      </div>
                    </div>

                    <div className="flex shrink-0 items-center gap-1.5">
                      {ctxText && (
                        <Badge variant="mono" size="xs">
                          {ctxText}
                        </Badge>
                      )}
                      {opt.badge && (
                        <Badge
                          variant={opt.badgeVariant ?? 'neutral'}
                          size="xs"
                        >
                          {opt.badge}
                        </Badge>
                      )}
                      {opt.icon && isSelected && (
                        <Check className="h-3.5 w-3.5 shrink-0 text-accent" />
                      )}
                    </div>
                  </Command.Item>
                );
              });

              if (!groupName) {
                return <div key="__default">{renderedItems}</div>;
              }
              return (
                <Command.Group key={groupName} heading={groupName}>
                  {renderedItems}
                </Command.Group>
              );
            })}

            {allowCustomValue && trimmedQuery && !exactExists && (
              <Command.Group heading="Custom">
                <Command.Item
                  value={`__custom__:${trimmedQuery}`}
                  keywords={[trimmedQuery]}
                  onSelect={() => handleSelect(trimmedQuery)}
                  className="flex items-center gap-2 rounded-lg px-2.5 py-1.5 text-xs"
                >
                  <Plus className="h-3.5 w-3.5 shrink-0 text-accent" />
                  <span className="truncate font-medium text-ink">
                    {customValueLabel
                      ? customValueLabel(trimmedQuery)
                      : `Use "${trimmedQuery}"`}
                  </span>
                </Command.Item>
              </Command.Group>
            )}
          </Command.List>

          {footerExtra && (
            <div className="border-t border-line bg-bg-subtle/70 p-1.5">
              {footerExtra}
            </div>
          )}
        </Command>
      </PopoverContent>
    </Popover>
  );
}

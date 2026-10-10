import * as Tooltip from '@radix-ui/react-tooltip';
import type { ButtonHTMLAttributes, ReactNode } from 'react';
import type { RemoteApplication } from '../domain/model';

export function AppIcon({ kind }: { kind: RemoteApplication['kind'] }) {
  return (
    <img
      className="app-icon"
      src={`/app-icons/${kind}.svg`}
      alt=""
      width={36}
      height={36}
    />
  );
}

export function IconButton({
  label,
  children,
  className = '',
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  label: string;
  children: ReactNode;
}) {
  return (
    <Tooltip.Root>
      <Tooltip.Trigger asChild>
        <button
          type="button"
          className={`icon-button ${className}`}
          aria-label={label}
          {...props}
        >
          {children}
        </button>
      </Tooltip.Trigger>
      <Tooltip.Portal>
        <Tooltip.Content className="tooltip" sideOffset={7}>
          {label}
          <Tooltip.Arrow />
        </Tooltip.Content>
      </Tooltip.Portal>
    </Tooltip.Root>
  );
}

export function Brand() {
  return (
    <div className="brand">
      <img src="/mark.svg" alt="" width="26" height="26" />
      <span>AnyRemote</span>
    </div>
  );
}

'use client';

import React from 'react';
import Link from 'next/link';
import { useRouter } from 'next/navigation';

/**
 * Link into the dApp (/app) for public pages.
 *
 * Next.js prefetches every <Link> that scrolls into view. Prefetching /app
 * runs its layout, which starts the whole Reown/WalletConnect kit (~230 KB of
 * wallet JS + two web3modal API calls) on the landing page for every visitor,
 * even ones who never open the app. This link prefetches only on intent —
 * hover, keyboard focus or touch — so opening the app stays instant.
 */
type Props = Omit<React.ComponentProps<typeof Link>, 'prefetch'>;

export default function AppLink({ href, onMouseEnter, onFocus, onTouchStart, ...rest }: Props) {
  const router = useRouter();
  const target = typeof href === 'string' ? href : href.pathname ?? '/app';
  const warm = () => { try { router.prefetch(target); } catch { /* best effort */ } };

  return (
    <Link
      href={href}
      prefetch={false}
      onMouseEnter={(e) => { warm(); onMouseEnter?.(e); }}
      onFocus={(e) => { warm(); onFocus?.(e); }}
      onTouchStart={(e) => { warm(); onTouchStart?.(e); }}
      {...rest}
    />
  );
}

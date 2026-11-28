import { cn } from '../lib/cn';
import { useVenues, type VenueId } from '../lib/venues';
import { Badge, type BadgeTone } from '../ui/misc';

interface VenueBadgeProps {
  venue: VenueId;
  /** 可选子命名空间（例如 Hyperliquid 的 HIP-3 dex） */
  sub?: string | null;
  /** 紧凑模式：用简称（如 HL / LT） */
  compact?: boolean;
  tone?: BadgeTone;
  dot?: boolean;
  className?: string;
}

/** 统一的交易所标识徽标：从 VenueProvider 解析展示名/简称，不再在各页面硬编码。 */
export function VenueBadge({ venue, sub, compact = false, tone = 'neutral', dot, className }: VenueBadgeProps) {
  const { venueName, venueShort } = useVenues();
  const label = compact ? venueShort(venue) : venueName(venue);
  return (
    <Badge tone={tone} dot={dot} className={cn('venue-badge', className)}>
      {label}
      {sub ? ` · ${sub}` : ''}
    </Badge>
  );
}

export interface PairLegSummary {
  venue: VenueId;
  symbol: string;
  sub?: string | null;
}

interface PairLabelProps {
  legA: PairLegSummary;
  legB: PairLegSummary;
  compact?: boolean;
  className?: string;
}

/** 跨交易所配对标签：`[HL] BTC ↔ [LT] BTC-PERP` */
export function PairLabel({ legA, legB, compact = true, className }: PairLabelProps) {
  const { venueShort, venueName } = useVenues();
  const fmtVenue = (v: VenueId) => (compact ? venueShort(v) : venueName(v));
  return (
    <span className={cn('pair-label', className)}>
      <span className="pair-leg">
        <span className="pair-leg-venue">{fmtVenue(legA.venue)}</span> {legA.symbol}
      </span>
      <span className="pair-leg-sep" aria-hidden="true">
        ↔
      </span>
      <span className="pair-leg">
        <span className="pair-leg-venue">{fmtVenue(legB.venue)}</span> {legB.symbol}
      </span>
    </span>
  );
}

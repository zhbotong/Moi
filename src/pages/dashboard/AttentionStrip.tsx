import { useNavigate } from 'react-router-dom';
import { Icon } from '../../icons';
import { Button } from '../../ui/Button';
import { attentionItems } from './attention';
import type { Overview } from './useOverview';

/** 总览最上面：需要你处理的事。一切正常时收成一行，别占地方 */
export function AttentionStrip({ data }: { data: Overview }) {
  const navigate = useNavigate();
  const items = attentionItems(data);
  // 没有 Bot 时没什么好说“一切正常”的（Bot 卡片的空状态会告诉你下一步）；但 Kill 生效这类事照样要显示
  if (items.length === 0 && data.bots.length === 0) return null;
  if (items.length === 0)
    return (
      <div className="ov-ok" role="status">
        <Icon name="checkCircle" size={16} />
        <span>没有需要你处理的事：没有 Kill，没有 Bot 异常或受限，24 小时内没有实盘告警。</span>
      </div>
    );
  return (
    <section className="ov-attn" aria-label="需要你处理">
      <h3 className="ov-attn-hd">需要你处理 · {items.length}</h3>
      <ul>
        {items.map((it) => (
          <li key={it.key} data-tone={it.tone}>
            <Icon name={it.tone === 'bad' ? 'siren' : 'alert'} size={16} />
            <div className="ov-attn-tx">
              <b>{it.title}</b>
              {it.detail && <span>{it.detail}</span>}
            </div>
            <Button size="sm" onClick={() => navigate(it.to)}>
              {it.cta}
            </Button>
          </li>
        ))}
      </ul>
    </section>
  );
}

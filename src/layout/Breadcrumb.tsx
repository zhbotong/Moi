import { Fragment } from 'react';
import { Link, useLocation } from 'react-router-dom';
import { getTrail } from '../config/menu';
import { Icon } from '../icons';

export function Breadcrumb() {
  const { pathname } = useLocation();
  const trail = getTrail(pathname);
  const last = trail.length - 1;
  return (
    <nav aria-label="面包屑" className="crumbs">
      <ol>
        {trail.map((c, i) => (
          <Fragment key={`${c.label}-${i}`}>
            <li className="crumb" data-last={i === last || undefined} aria-current={i === last ? 'page' : undefined}>
              {c.to && i < last ? <Link to={c.to}>{c.label}</Link> : <span>{c.label}</span>}
            </li>
            {i < last && <Icon name="chevronRight" size={13} className="crumb-sep" />}
          </Fragment>
        ))}
      </ol>
    </nav>
  );
}

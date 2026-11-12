import { useLocation, useNavigate } from 'react-router-dom';
import { PageHeader } from '../layout/PageContainer';
import { Button } from '../ui/Button';
import { Card, Empty } from '../ui/misc';

/** 地址对不上任何页面（链接失效、手输错了、旧标签页指向已经拿掉的页面） */
export default function NotFound() {
  const { pathname } = useLocation();
  const navigate = useNavigate();
  return (
    <>
      <PageHeader title="页面未找到" description={`没有找到 ${pathname}`} />
      <Card>
        <Empty
          icon="compass"
          title="这里什么都没有"
          description="链接可能已失效，回到总览继续浏览吧。"
          actions={
            <Button variant="primary" icon="dashboard" onClick={() => navigate('/')}>
              回到总览
            </Button>
          }
        />
      </Card>
    </>
  );
}

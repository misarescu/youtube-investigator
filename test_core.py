import unittest,tempfile, pathlib
from unittest.mock import patch
from core import Store,video_id,search_videos
class Test(unittest.TestCase):
    def test_pipeline(self):
        with tempfile.TemporaryDirectory() as d:
            s=Store(str(pathlib.Path(d)/'db')); v='abcdefghijk'; rows=[dict(start=12,end=18,text='Revenue doubled'),dict(start=18,end=24,text='Forecast uncertain')]
            a=s.ingest(v,rows,'synthetic'); self.assertFalse(a['duplicate']); self.assertTrue(s.ingest(v,rows,'synthetic')['duplicate'])
            result=s.search('revenue'); self.assertEqual(len(result),1); self.assertTrue(result[0]['timestamp_url'].endswith('t=12s')); self.assertEqual(len(s.context(a['source_id'],10,25)),2); self.assertEqual(s.search('revenue', 'ABCDEFGHIJK'),[])
            with self.assertRaises(ValueError): s.ingest(v,[dict(start=3,end=2,text='bad')],'test')
    def test_urls(self):
        self.assertEqual(video_id('https://youtu.be/abcdefghijk?t=12'),'abcdefghijk')
        with self.assertRaises(ValueError): video_id('https://evil.com/watch?v=abcdefghijk')
    @patch('core.api')
    def test_discovery(self,api):
        api.return_value={'items':[{'id':{'videoId':'abcdefghijk'},'snippet':{'title':'test','channelTitle':'test','publishedAt':'2025-01-01'}}]}
        self.assertEqual(search_videos('test')['videos'][0]['video_id'],'abcdefghijk')
if __name__=='__main__': unittest.main()

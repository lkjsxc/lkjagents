"""Conservative project inventory and launch-turn readback regressions."""
import json
import os
import unittest

from tests import test_chatgpt_extension as fixtures

chatgpt = fixtures.chatgpt
PROJECT = 'https://chatgpt.com/g/g-p-' + 'a' * 32 + '-fixture/project'
URL = PROJECT.replace('/project', '/c/' + 'b' * 32)
OTHER = URL[:-1] + 'c'
MESSAGE = 'You are crew member chatgpt:fixture. Follow the exact launch instructions.'


@unittest.skipUnless(os.environ.get('CREW_TEST_CHROME') and os.environ.get('CREW_TEST_MCP_MODULES'),
                     'set CREW_TEST_CHROME and CREW_TEST_MCP_MODULES')
class DiscoveryGuardsTests(unittest.TestCase):
    evaluate = fixtures.XhighBrowserTests.evaluate

    def discover(self, *, project_html, variants, project_tick='', conversation_tick=''):
        code = chatgpt.DISCOVER_JS.replace('%FIND%', chatgpt.FIND_JS).replace('%READ%', chatgpt.READ_JS).replace(
            '__PARAMS__', json.dumps({'project': 'fixture', 'projectUrl': PROJECT, 'submissionPrompt': MESSAGE}))
        return self.evaluate(f"""
const discover={code};
const project={json.dumps(PROJECT)}, prompt={json.dumps(MESSAGE)};
const urls=[{json.dumps(URL)}, {json.dumps(OTHER)}], variants={json.dumps(variants)};
let visits=[], projectMs=0, waits=[];
const turn=(text,id='first-user',hidden=false)=>'<div data-message-author-role="user" data-message-id="'+id+'"'+
 (hidden?' style="display:none"':'')+'>'+text+'</div>';
await page.route(project,r=>r.fulfill({{contentType:'text/html',body:{json.dumps(project_html)}}}));
await page.route(/\\/c\\//,r=>{{
 const index=urls.indexOf(r.request().url()), variant=variants[index];visits.push(index);
 const body=variant==='hidden'?turn(prompt,'first-user',true)+turn('A later message','later-user'):
   variant==='wrong'?turn('A different launch'):turn(prompt);
 return r.fulfill({{contentType:'text/html',body:'<main>'+body+'</main>'}});
}});
const evaluate=page.evaluate.bind(page);
page.waitForTimeout=async ms=>{{
 waits.push(ms);
 if(page.url()===project){{
  projectMs+=ms;
  {project_tick}
 }} else {{
  {conversation_tick}
 }}
}};
const result=JSON.parse(await discover(page));
return {{result,visits,projectMs,waits}};
""")

    @staticmethod
    def link(url, preview=MESSAGE):
        return '<a href="'+url+'"><div>Same title</div><div class="truncate">'+preview+'</div></a>'

    def test_incomplete_handle_and_optional_prefix_do_not_prune_exact_candidates(self):
        for preview in ['You are crew member chatgpt:fi', 'You are chatgpt:fixture. Follow instructions.']:
            with self.subTest(preview=preview):
                result = self.discover(project_html='<main><h1>fixture</h1>'+self.link(URL, preview)+'</main>',
                                       variants=['exact'])
                self.assertTrue(result['result']['ok'], result)
                self.assertEqual(result['visits'], [0])
                self.assertEqual(result['result']['url'], URL)

    def test_full_other_handle_still_narrows_the_candidate_inventory(self):
        result = self.discover(project_html='<main><h1>fixture</h1>'+self.link(URL)+
            self.link(OTHER, 'You are crew member chatgpt:other. Different work.')+'</main>', variants=['exact','wrong'])
        self.assertTrue(result['result']['ok'], result)
        self.assertEqual(result['visits'], [0])
        self.assertEqual(result['result']['discovery']['listed'], 2)

    def test_virtualized_middle_rows_are_read_before_exhaustion(self):
        html = ('<main><h1>fixture</h1><div id="list" style="height:180px;overflow-y:auto">'
            '<div style="height:1800px;position:relative"><div id="rows"></div></div></div>'
            '<script>window.paint=()=>{const box=document.querySelector("#list"), rows=document.querySelector("#rows");'
            'const index=Math.floor(box.scrollTop/180);'
            'const url=index===0?'+json.dumps(URL)+':index===4?'+json.dumps(OTHER)+':'+json.dumps(PROJECT.replace('/project', '/c/'))+'+"e".repeat(31)+index;'
            'const preview=index===0||index===4?'+json.dumps(MESSAGE)+':"You are crew member chatgpt:other. Different work.";'
            'rows.innerHTML=\'<a href="\'+url+\'" style="position:absolute;top:\'+(index*180)+\'px"><div class="truncate">\'+preview+\'</div></a>\';'
            '};window.paint();</script></main>')
        result = self.discover(project_html=html, variants=['exact','exact'],
            project_tick='await evaluate(()=>window.paint());')
        self.assertFalse(result['result']['ok'], result)
        self.assertEqual(set(result['result']['matches']), {URL, OTHER})
        self.assertEqual(set(result['visits']), {0, 1})

    def test_rows_delayed_beyond_three_seconds_prevent_false_uniqueness(self):
        html = '<main><h1>fixture</h1>'+self.link(URL)+'<div id="later"></div></main>'
        second = self.link(OTHER)
        result = self.discover(project_html=html, variants=['exact','exact'], project_tick=f'''
if(projectMs>=4500) await evaluate(html=>document.querySelector('#later').innerHTML=html,{json.dumps(second)});
''')
        self.assertFalse(result['result']['ok'], result)
        self.assertEqual(set(result['result']['matches']), {URL, OTHER})
        self.assertGreaterEqual(result['projectMs'], 14000)

    def test_skeleton_keeps_project_inventory_unsettled(self):
        html = '<main><h1>fixture</h1>'+self.link(URL)+'<div class="skeleton" style="height:20px">Loading</div></main>'
        result = self.discover(project_html=html, variants=['exact'])
        self.assertFalse(result['result']['ok'], result)
        self.assertEqual(result['visits'], [])
        self.assertIn('did not settle', result['result']['why'])

    def test_hidden_first_turn_cannot_be_silently_classified_as_a_nonmatch(self):
        html = '<main><h1>fixture</h1>'+self.link(URL)+self.link(OTHER)+'</main>'
        result = self.discover(project_html=html, variants=['exact','hidden'])
        self.assertFalse(result['result']['ok'], result)
        self.assertEqual(result['result']['matches'], [URL])
        self.assertEqual(result['result']['unreadable'], 1)

    def test_second_read_limit_stops_before_opening_another_candidate(self):
        html = '<main><h1>fixture</h1>'+self.link(URL)+self.link(OTHER)+'</main>'
        result = self.discover(project_html=html, variants=['exact','exact'], conversation_tick='''
if(ms===6000 && page.url()===urls[0]) await evaluate(()=>{
 document.querySelector('main').innerHTML='A temporary limit is preventing this chat from loading. Try again later.';
});
''')
        self.assertFalse(result['result']['ok'], result)
        self.assertEqual(result['visits'], [0])
        self.assertIn('temporarily limiting', result['result']['why'])

    def test_zero_or_one_based_turn_ordinals_do_not_reject_exact_launches(self):
        for index in (0, 1):
            with self.subTest(index=index):
                html = ('<main><article data-testid="conversation-turn-'+str(index)+'">'
                    '<div data-message-author-role="user" data-message-id="visible-user">'
                    + MESSAGE + '</div></article></main>')
                result = self.evaluate(f"""
await page.setContent({json.dumps(html)});
return await page.evaluate(prompt=>({chatgpt.READ_JS})('stop',null,prompt,false,false,true),{json.dumps(MESSAGE)});
""")
                self.assertEqual(result['first_user_index'], index)
                self.assertTrue(result['first_user_readable'])
                self.assertEqual(result.get('submitted_user_id'), 'visible-user')

    def test_missing_rows_do_not_claim_a_complete_inventory(self):
        result = self.discover(project_html='<main><h1>fixture</h1><div></div></main>', variants=[])
        self.assertFalse(result['result']['ok'], result)
        self.assertEqual(result['visits'], [])
        self.assertIn('did not settle', result['result']['why'])
        self.assertTrue(result['result']['uncertain'])

import test from 'node:test';
import assert from 'node:assert/strict';
import {filterTorrents} from './filters.mjs';
const rows=[{name:'Debian ISO',hash:'a',paused:false,stats:{finished:true},labels:{category:'Linux',tags:['stable']}},{name:'Ubuntu',hash:'b',paused:true,stats:{},labels:{category:'Linux',tags:['test']}},{name:'Art',hash:'c',paused:false,stats:{},labels:{category:'Media',tags:[]}}];
test('case-insensitive search includes tags',()=>assert.deepEqual(filterTorrents(rows,{query:' STABLE ',category:'',state:''}),[rows[0]]));
test('combined category and state',()=>assert.deepEqual(filterTorrents(rows,{query:'',category:'Linux',state:'paused'}),[rows[1]]));
test('no filters returns all without mutation',()=>assert.deepEqual(filterTorrents(rows,{query:'',category:'',state:''}),rows));
test('mismatch returns empty',()=>assert.deepEqual(filterTorrents(rows,{query:'Ubuntu',category:'Media',state:''}),[]));

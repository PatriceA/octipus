//! A filesystem operation on the remote account of an SSH execution
//! environment (src/tools/filesystem/environment-operations.ts): the
//! filesystem tool's handlers, the scorer host's `file_exists` and the
//! workspace snapshot of a stage that ran there.
//!
//! The request travels as base64 JSON on stdin through the environment's
//! SSH transport ([`crate::environment::environment_exec`]) and runs under
//! the remote account's `node`, like every other SSH run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::environment::{Backend, environment_exec, quote_runtime_arg};
use crate::js_regex::safe_regexp;
use crate::shell::exec::ExecOptions;
use crate::{ToolContext, ToolError};

/// `REMOTE_FILESYSTEM_PROGRAM`, byte for byte (pinned by
/// `remote_program_is_nodes`): run by the remote account's `node`.
// ponytail: remote hosts still need `node`, as for REMOTE_COMMAND_PROGRAM.
pub const REMOTE_FILESYSTEM_PROGRAM: &str = r"
const f=require('node:fs'),p=require('node:path'),c=require('node:crypto');let lock,mutated=false;
try {
const q=JSON.parse(Buffer.from(f.readFileSync(0,'utf8'),'base64').toString('utf8'));
const inside=(r,x)=>{const d=p.relative(r,x);return d===''||(!p.isAbsolute(d)&&d!=='..'&&!d.startsWith('../'))};
const roots=q.roots.map(r=>f.realpathSync(r));
function target(raw){
 if(typeof raw!=='string'||raw.includes('\0'))throw Error('Choose a valid path');
 const x=p.resolve(q.cwd,raw);if(!q.roots.map(r=>p.resolve(r)).some(r=>inside(r,x))&&!roots.some(r=>inside(r,x)))throw Error('Path is outside approved remote folders');
 const exists=x=>{try{f.lstatSync(x);return true}catch(e){if(e.code==='ENOENT')return false;throw e}};
 let a=x;while(!exists(a)){const n=p.dirname(a);if(n===a)throw Error('No existing parent');a=n}
 const real=p.resolve(f.realpathSync(a),p.relative(a,x));if(!roots.some(r=>inside(r,real)))throw Error('Symlink leaves approved remote folders');return real;
}
const a=q.args,op=q.operation;
const path=target(a.path??a.source??'.');let result;
function text(){const s=f.statSync(path);if(s.size>1048576)throw Error('File is too large; maximum is 1 MiB');return f.readFileSync(path,a.encoding??'utf8')}
function listing(dir,recursive,hidden,depth=0,out=[]){
 if(depth>32||out.length>=1000)return out;
 for(const e of f.readdirSync(dir,{withFileTypes:true})){
  if(!hidden&&e.name.startsWith('.'))continue;
  const full=p.join(dir,e.name);if(e.isSymbolicLink())continue;
  out.push({name:e.name,path:full,type:e.isDirectory()?'directory':'file'});
  if(out.length>=1000)break;if(recursive&&e.isDirectory())listing(full,true,hidden,depth+1,out);
 }return out;
}
if(op==='changes'||op==='change_diff'||op==='git_head'){
 const cp=require('node:child_process'),root=f.realpathSync(q.cwd);
 const git=(args,optional=false)=>{try{return cp.execFileSync('git',args,{cwd:root,encoding:'utf8',timeout:10000,maxBuffer:1048576,stdio:['ignore','pipe','pipe']})}catch(e){if(optional&&typeof e.status==='number')return null;throw e}};
 const top=git(['rev-parse','--show-toplevel'],true),isRepo=top&&f.realpathSync(top.trim())===root;
 if(op==='git_head'){const head=isRepo?git(['rev-parse','--short','HEAD'],true):null;result=head?head.trim()+(git(['status','--porcelain','--untracked-files=no']).trim()?' plus uncommitted changes':''):null}
 else if(op==='changes'){
 if(!isRepo)result={isGitRepo:false,changes:[]};else{
 const changes=git(['status','--porcelain','-z','--no-renames']).split('\0').filter(Boolean).slice(0,500).map(e=>({path:e.slice(3),status:e.startsWith('??')?'untracked':e.slice(0,2).includes('R')?'renamed':e.slice(0,2).includes('D')?'deleted':e.slice(0,2).includes('A')?'added':'modified'}));
 const branch=git(['rev-parse','--abbrev-ref','HEAD'],true)?.trim();result={isGitRepo:true,changes,...(branch&&branch!=='HEAD'?{branch}:{})};}
 }else{
 if(!inside(root,path))throw Error('Diff is outside this project');const rel=p.relative(root,path);let modified='',original='',truncated=false;
 const onDisk=f.existsSync(path);if(onDisk){const fd=f.openSync(path,'r');try{const size=f.fstatSync(fd).size,b=Buffer.alloc(Math.min(131072,size));f.readSync(fd,b,0,b.length,0);modified=b.toString('utf8');truncated=size>b.length}finally{f.closeSync(fd)}}
 const inHead=isRepo&&git(['cat-file','-e','HEAD:'+rel],true)!==null;
 if(inHead){const show=git(['cat-file','--filters','HEAD:'+rel],true);if(show===null)truncated=true;else{const b=Buffer.from(show);original=b.subarray(0,131072).toString('utf8');if(b.length>131072)truncated=true}}
 result={path:rel,status:!inHead&&onDisk?'added':inHead&&!onDisk?'deleted':'modified',original,modified,truncated};
 }
}else if(op==='snapshot'){
 const files=[],cfg=a.config,pruned=new Set(cfg.pruned),egg=new Set(cfg.egg),max=cfg.maxFiles;let truncated=false;
 const harness=r=>r===cfg.spill||r.startsWith(cfg.spill+'/');
 function walk(dir){if(truncated)return;let entries;try{entries=f.readdirSync(dir,{withFileTypes:true})}catch(e){if(e.code!=='ENOENT')truncated=true;return}
 entries.sort((a,b)=>a.name<b.name?-1:a.name>b.name?1:0);
 for(const e of entries){if(truncated)return;const full=p.join(dir,e.name),rel=p.relative(path,full);
 if(e.isDirectory()){if(!pruned.has(e.name)&&!harness(rel))walk(full);continue}
 if(!e.isFile()||cfg.suffixes.some(s=>e.name.endsWith(s)))continue;
 const parts=rel.split('/');if(parts.length>=2&&parts[parts.length-2].endsWith('.egg-info')&&egg.has(parts[parts.length-1]))continue;
 if(files.length>=max){truncated=true;return}try{const s=f.statSync(full);files.push([rel,s.mtimeMs+':'+s.size])}catch(e){if(e.code!=='ENOENT')truncated=true}
 }}walk(path);result={files,truncated};
}else if(op==='read_session_file'){
 const stat=f.statSync(path);if(stat.isDirectory())result={type:'directory',path,entries:listing(path,false,true).map(e=>({name:e.name,path:e.path,isDirectory:e.type==='directory'}))};
 else if(stat.size>524288)result={type:'too-large',path,size:stat.size};
 else {const b=f.readFileSync(path),version=c.createHash('sha256').update(b).update(String(stat.mtimeMs)).digest('hex');
 const mime={'.png':'image/png','.jpg':'image/jpeg','.jpeg':'image/jpeg','.gif':'image/gif','.webp':'image/webp'}[p.extname(path).toLowerCase()];
 const meta={path,version,size:b.length,modifiedAt:stat.mtime.toISOString()};
 result=mime?{...meta,type:'image',mimeType:mime,dataUrl:'data:'+mime+';base64,'+b.toString('base64')}:b.includes(0)?{...meta,type:'binary'}:{...meta,type:'text',content:b.toString('utf8')};}
}else if(op==='write_session_file'){
 const lockPath=p.join(roots[0],'.octipus-file-lock-'+c.createHash('sha256').update(path).digest('hex'));
 try{f.mkdirSync(lockPath);lock=lockPath}catch(e){if(e.code==='EEXIST')throw Object.assign(Error('File is being edited or a previous write was interrupted. Inspect the lock before retrying.'),{code:'CONFLICT',status:409});throw e}
 const before=f.existsSync(path)?f.readFileSync(path):null,stat=before?f.statSync(path):null;
 const version=before?c.createHash('sha256').update(before).update(String(stat.mtimeMs)).digest('hex'):null;
 if(a.baseVersion&&a.baseVersion!==version)throw Object.assign(Error('File changed since it was opened. Reload before saving.'),{code:'CONFLICT',status:409});
 if(typeof a.content!=='string'||Buffer.byteLength(a.content)>524288)throw Error('Choose text up to 512 KiB');
 mutated=true;f.mkdirSync(p.dirname(path),{recursive:true});f.writeFileSync(path,a.content,'utf8');const after=f.statSync(path);
 result={path,version:c.createHash('sha256').update(a.content).update(String(after.mtimeMs)).digest('hex'),size:after.size,modifiedAt:after.mtime.toISOString()};
}else if(op==='read_file'){const content=text();result={path,content,size:content.length}}
else if(op==='write_file'||op==='append_file'){
 if(typeof a.content!=='string')throw Error('content must be a string');
 if(Buffer.byteLength(a.content)>1048576)throw Error('Content is too large');
 mutated=true;if(a.createDirs!==false)f.mkdirSync(p.dirname(path),{recursive:true});
 if(op==='append_file')f.appendFileSync(path,a.content,'utf8');else f.writeFileSync(path,a.content,'utf8');
 result={success:true,path,bytesWritten:Buffer.byteLength(a.content)};
}else if(op==='edit_file'){
 const before=text();if(typeof a.old_string!=='string'||!a.old_string||typeof a.new_string!=='string'||a.old_string===a.new_string)throw Error('Choose a non-empty old_string and a different new_string');
 const count=before.split(a.old_string).length-1;if(!count||(!a.replace_all&&count!==1))throw Error('old_string must match exactly once, or use replace_all');
 const content=a.replace_all?before.split(a.old_string).join(a.new_string):before.replace(a.old_string,()=>a.new_string);
 mutated=true;f.writeFileSync(path,content,'utf8');result={success:true,path,replacements:a.replace_all?count:1};
}else if(op==='list_directory')result={path,entries:listing(path,a.recursive===true,a.includeHidden===true)};
else if(op==='file_info'){const s=f.statSync(path);result={path,name:p.basename(path),isFile:s.isFile(),isDirectory:s.isDirectory(),size:s.size,created:s.birthtime.toISOString(),modified:s.mtime.toISOString(),permissions:(s.mode&511).toString(8)}}
else if(op==='create_directory'){mutated=true;f.mkdirSync(path,{recursive:a.recursive!==false});result={success:true,path}}
else if(op==='delete_file'){if(roots.includes(f.realpathSync(path)))throw Error('Cannot delete an environment root');mutated=true;f.rmSync(path,{recursive:a.recursive===true});result={success:true,path}}
else if(op==='copy_file'||op==='move_file'){const dest=target(a.destination);mutated=true;f.mkdirSync(p.dirname(dest),{recursive:true});if(op==='copy_file')f.copyFileSync(path,dest);else f.renameSync(path,dest);result={success:true,source:path,destination:dest}}
else if(op==='search_files'){
 if(typeof a.pattern!=='string'||a.pattern.length>200)throw Error('Choose a short filename pattern');
 const pattern=new RegExp(a._validatedPattern),results=[];let scanned=0,truncated=false;
 const limit=Math.max(1,Math.min(1000,Number(a.maxResults)||100));
 function search(dir,depth=0){if(depth>32){truncated=true;return}for(const e of f.readdirSync(dir,{withFileTypes:true})){
 if(results.length>=limit){truncated=true;return}if(++scanned>100000){truncated=true;return}if(e.isSymbolicLink())continue;
 const full=p.join(dir,e.name);pattern.lastIndex=0;if(pattern.test(e.name))results.push(p.relative(f.realpathSync(q.cwd),full));if(e.isDirectory())search(full,depth+1);
 }}search(path);result={pattern:a.pattern,results,truncated};
}else throw Error('Unsupported filesystem operation');
let encoded=JSON.stringify(result);if(op==='snapshot'&&Buffer.byteLength(encoded)>800000)encoded=JSON.stringify({files:[],truncated:true});if(Buffer.byteLength(encoded)>900000)throw Error('Response is too large; read a smaller file or directory');process.stdout.write(encoded);
} catch(error) { process.stdout.write(JSON.stringify({__error:true,notExecuted:!mutated,message:error.message,code:error.code??'REMOTE_FILESYSTEM',status:error.status??(error.code==='ENOENT'?404:error.code==='EACCES'?403:400)})); process.exitCode=1; } finally { if(lock) f.rmdirSync(lock); }
";

/// `payload.length > 1_500_000`: the base64 request's limit.
const MAX_PAYLOAD: usize = 1_500_000;

/// `withFileMutationQueue`: one operation at a time per remote path.
// ponytail: the key map only grows (one small entry per path touched);
// evict idle keys if a process ever touches millions of remote paths.
static QUEUES: Mutex<Option<HashMap<String, Arc<Mutex<()>>>>> = Mutex::new(None);

fn queue(key: String) -> Arc<Mutex<()>> {
    let mut map = QUEUES.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(map.get_or_insert_with(HashMap::new).entry(key).or_default())
}

/// JavaScript `new RegExp(s).source` for a pattern `safeRegExp` accepted:
/// `(?:)` for an empty one, an unescaped `/` and line terminators escaped.
fn regexp_source(pattern: &str) -> String {
    if pattern.is_empty() {
        return "(?:)".into();
    }
    let mut out = String::with_capacity(pattern.len());
    let mut escaped = false;
    let mut class = false;
    for c in pattern.chars() {
        match c {
            '\n' => out.push_str(if escaped { "n" } else { "\\n" }),
            '\r' => out.push_str(if escaped { "r" } else { "\\r" }),
            '\u{2028}' => out.push_str(if escaped { "u2028" } else { "\\u2028" }),
            '\u{2029}' => out.push_str(if escaped { "u2029" } else { "\\u2029" }),
            '/' if !escaped && !class => out.push_str("\\/"),
            c => out.push(c),
        }
        if !escaped {
            match c {
                '[' => class = true,
                ']' => class = false,
                _ => {}
            }
        }
        escaped = !escaped && c == '\\';
    }
    out
}

/// `remoteFilesystemOperation(operation, args, context)`.
///
/// # Errors
/// No SSH environment selected or a request over the limit (`NotExecuted`);
/// the remote program's refusal (`NotExecuted` when it changed nothing,
/// else `Failed`, with its message); an interrupted run or an answer that
/// is not the program's JSON (`Failed`).
pub fn remote_filesystem_operation(
    operation: &str,
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let Some(environment) = ctx
        .environment
        .as_ref()
        .filter(|e| e.backend == Backend::Ssh)
    else {
        return Err(ToolError::NotExecuted(
            "No remote environment selected".into(),
        ));
    };
    let cwd = ctx
        .project_path
        .clone()
        .or_else(|| environment.roots.first().cloned())
        .unwrap_or_default();
    let mut args = args.clone();
    if operation == "search_files" {
        // `String(args.pattern ?? '')`.
        let raw = match args.get("pattern") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
        };
        let pattern = crate::filesystem::glob_or_regex(&raw);
        if safe_regexp(&pattern).is_none() {
            return Ok(json!({
                "pattern": args.get("pattern").cloned().unwrap_or(Value::Null),
                "results": [],
                "error": "Invalid or too complex regex pattern",
            }));
        }
        args.insert("_validatedPattern".into(), json!(regexp_source(&pattern)));
    }
    // `hasAccountAuthority ? accountFileRoots(environment) : roots`; over
    // SSH the account's roots are `/`.
    let roots = if ctx.account_authority {
        vec!["/".to_owned()]
    } else {
        environment.roots.clone()
    };
    let request = json!({ "operation": operation, "args": args, "roots": roots, "cwd": cwd });
    let payload = base64::engine::general_purpose::STANDARD.encode(request.to_string());
    if payload.len() > MAX_PAYLOAD {
        return Err(ToolError::NotExecuted(
            "Filesystem request is too large".into(),
        ));
    }
    let target = args
        .get("path")
        .filter(|v| !v.is_null())
        .or_else(|| args.get("source").filter(|v| !v.is_null()))
        .map_or_else(|| ".".to_owned(), js_string);
    let lock = queue(format!(
        "ssh:{}:{}",
        environment.id,
        crate::paths::resolve(&[&cwd, &target])
    ));
    let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let options = ExecOptions {
        timeout: Some(Duration::from_secs(30)),
        input: Some(payload),
        ..ExecOptions::default()
    };
    let result = environment_exec(
        environment,
        &format!("node -e {}", quote_runtime_arg(REMOTE_FILESYSTEM_PROGRAM)),
        &cwd,
        &options,
        ctx.account_authority,
    )?;
    if result.killed {
        return Err(ToolError::Failed(
            "Remote filesystem operation was interrupted; inspect its outcome before retrying a write".into(),
        ));
    }
    let invalid = || ToolError::Failed("Remote filesystem returned an invalid response".into());
    let parsed: Value = serde_json::from_str(&result.stdout).map_err(|_| invalid())?;
    if crate::truthy(parsed.get("__error")) {
        let message = js_string(parsed.get("message").unwrap_or(&Value::Null));
        return Err(if parsed.get("notExecuted") == Some(&Value::Bool(true)) {
            ToolError::NotExecuted(message)
        } else {
            ToolError::Failed(message)
        });
    }
    if result.exit_code != Some(0) {
        return Err(invalid());
    }
    Ok(parsed)
}

/// JavaScript `String(v)` for a JSON value.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "undefined".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_program_is_nodes() {
        let ts = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../src/tools/filesystem/environment-operations.ts"
        ));
        // The Node reference leaves with Phase 6; then this pin goes too.
        let Ok(ts) = ts else { return };
        let start = ts.find("String.raw`").map(|i| i + "String.raw`".len());
        let end = ts.find("`;\n\nexport async function remoteFilesystemOperation");
        let (Some(start), Some(end)) = (start, end) else {
            panic!("Node's REMOTE_FILESYSTEM_PROGRAM moved");
        };
        assert_eq!(&ts[start..end], REMOTE_FILESYSTEM_PROGRAM);
    }

    #[test]
    fn regexp_source_is_javascripts() {
        assert_eq!(regexp_source(""), "(?:)");
        assert_eq!(regexp_source("^.*\\.rs$"), "^.*\\.rs$");
        assert_eq!(regexp_source("a/b"), "a\\/b");
        assert_eq!(regexp_source("a\\/b"), "a\\/b");
        assert_eq!(regexp_source("[/]"), "[/]");
    }

    #[test]
    fn without_ssh_nothing_runs() {
        let err = remote_filesystem_operation("read_file", &Map::new(), &ToolContext::default());
        assert!(
            matches!(err, Err(ToolError::NotExecuted(ref m)) if m == "No remote environment selected")
        );
    }
}

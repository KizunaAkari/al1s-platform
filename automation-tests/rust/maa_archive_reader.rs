use std::{
    io::{Cursor, Write},
    path::Path,
    process::Command,
};

use base64::engine::general_purpose::STANDARD;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::*;

#[test]
fn reads_python_archives_and_rejects_the_same_invalid_entries() {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let output=Command::new(python).current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c",r#"
import base64, hashlib, io, json, pathlib, stat, sys, warnings, zipfile
sys.path.insert(0, str(pathlib.Path.cwd().parents[1] / 'automation-tests' / 'backend'))
from al1s.maa.archive import parse_script_archive
from al1s.maa.archive_format import canonical_json, logical_payload
from al1s.maa.archive_writer import ExportScript, build_script_archive
from al1s.maa.errors import ArchiveValidationError
from tests.maa_archive_fixture import FixtureScript, build_archive, image_data_url

package='com.example.archive'
what='阶段一'
data=image_data_url(b'sample image')
def doc(kind,steps):
    return dict(version=2, script_type=kind, target=dict(application_package=package),
                steps=steps,cleanup_on_finish=kind=='module_end')
legacy=build_archive(FixtureScript(what,doc('module_process',[dict(action='wait',seconds=1, **{'field~/image_base64':data})]),package,'档案'))
def script(n,name,kind,steps):
    return ExportScript(f'00000000-0000-0000-0000-{n:012x}',name,package,'档案',doc(kind,steps))
start=script(1,'开始','module_start',[dict(action='wait',seconds=1)])
process=script(2,what,'module_process',[dict(action='wait', seconds=1, **{'field~/image_base64':data})])
end=script(3,'结束','module_end',[dict(action='cleanup')])
portable=build_script_archive([process])
strategy=build_script_archive([start,process,end],strategy=dict(name='方案',default_parameters={'scale':1e-6},
    modules=[dict(source_script_id=s.source_script_id,wait_after_ms=wait) for s,wait in [(start,3),(process,1),(process,0),(end,0)]]))

with zipfile.ZipFile(io.BytesIO(portable)) as src:
    entries=[(key,src.read(key)) for key in src.namelist()]

def rebuilt(items, codec=zipfile.ZIP_DEFLATED):
    result=io.BytesIO()
    with warnings.catch_warnings():
        warnings.simplefilter('ignore', UserWarning)
        with zipfile.ZipFile(result,'w',codec) as out:
            for key,data in items:
                out.writestr(key,data,compress_type=codec)
    return result.getvalue()

def describe(body):
    try:
        parsed=parse_script_archive(body)
    except ArchiveValidationError as error:
        return {'error':error.code,'context':error.context}
    return dict(schema=parsed.schema, logical=parsed.logical_sha256,physical=parsed.archive_sha256,categories=parsed.categories,
        strategy=parsed.strategy,count=parsed.resource_reference_count,
        scripts=[dict(ordinal=s.ordinal,name=s.name,kind=s.script_type,application_package=s.application_package,
            application_display_name=s.application_display_name,source_script_id=s.source_script_id,document=s.document,
            resources=[dict(pointer=r.pointer,sha256=r.sha256,media_type=r.media_type,size_bytes=r.size_bytes,role=r.role)
                       for r in s.resources]) for s in parsed.scripts],
        resources={digest:dict(media_type=r.media_type,size_bytes=r.size_bytes,body=base64.b64encode(r.body).decode()) for digest,r in parsed.resources.items()})

resource=next(name for name,_ in entries if name.startswith('resources/'))
bad_resource=rebuilt([(name,b'wrong' if name==resource else body) for name,body in entries])
unsafe=rebuilt(entries+[('../unlisted',b'')])
duplicate=rebuilt(entries+[entries[0]])
unlisted=rebuilt(entries+[('extra.json',b'{}')])
missing=rebuilt([(name,body) for name,body in entries if name!='report.json'])
bad_report=rebuilt([(name,b'{}' if name=='report.json' else body) for name,body in entries])

utf=dict(entries)
manifest=json.loads(utf['manifest.json'])
utf['categories.json']=utf['categories.json'].decode().encode('utf-16')
manifest['categories_sha256']=hashlib.sha256(utf['categories.json']).hexdigest()
manifest['logical_sha256']=hashlib.sha256(canonical_json(logical_payload(manifest))).hexdigest()
utf['manifest.json']=canonical_json(manifest)

link=zipfile.ZipInfo('link');link.create_system=3;link.external_attr=(stat.S_IFLNK|0o777)<<16
symlink=rebuilt(entries+[(link,b'ignored')])
limit=zipfile.ZIP64_LIMIT
try:
    zipfile.ZIP64_LIMIT=64
    zip64=rebuilt(entries)
finally:
    zipfile.ZIP64_LIMIT=limit
assert b'PK\x06\x06' in zip64

cases=[legacy,portable,strategy,rebuilt(utf.items()),zip64,bad_resource,unsafe,duplicate,unlisted,missing,bad_report,symlink]
cases.extend(rebuilt(entries,codec) for codec in (zipfile.ZIP_STORED, zipfile.ZIP_BZIP2, zipfile.ZIP_LZMA))
print(json.dumps([{'zip':base64.b64encode(body).decode(),'expected':describe(body)} for body in cases]))
"#]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cases = serde_json::from_slice::<Vec<Value>>(&output.stdout).unwrap();
    for (index, case) in cases.into_iter().enumerate() {
        let bytes = STANDARD.decode(case["zip"].as_str().unwrap()).unwrap();
        let mode = if index == 4 {
            Intake::Stored
        } else {
            Intake::Upload
        };
        let result = match Archive::open(Cursor::new(bytes), mode) {
            Ok(archive) => describe(archive),
            Err(Error::Domain { code, .. }) => json!({"error":code,"context":{}}),
            Err(Error::Detailed { code, context, .. }) => json!({"error":code,"context":context}),
            Err(error) => panic!("unexpected error: {error:?}"),
        };
        assert_eq!(result, case["expected"], "Python archive case {index}");
    }
}

fn describe(mut archive: Archive<Cursor<Vec<u8>>>) -> Value {
    let mut scripts = Vec::new();
    for index in 0..archive.scripts.len() {
        let document = archive.document(index).unwrap();
        let script = &archive.scripts[index];
        scripts.push(json!({"ordinal":script.ordinal,"name":script.name,"kind":script.kind,
            "application_package":script.application_package,"application_display_name":script.application_display_name,
            "source_script_id":script.source_script_id,"document":document,"resources":script.resources.iter().map(|r|
                json!({"pointer":r.pointer,"sha256":r.sha256,"media_type":r.media_type,"size_bytes":r.size_bytes,"role":r.role})).collect::<Vec<_>>() }));
    }
    let mut resources = serde_json::Map::new();
    for digest in archive.resources.keys().cloned().collect::<Vec<_>>() {
        let body = archive.resource(&digest).unwrap();
        let resource = &archive.resources[&digest];
        resources.insert(digest,json!({"media_type":resource.media_type,"size_bytes":resource.size_bytes,"body":STANDARD.encode(body)}));
    }
    json!({"schema":archive.schema,"logical":archive.logical_sha256,"physical":archive.archive_sha256,
         "categories":archive.categories,"strategy":archive.strategy,"count":archive.resource_reference_count,
         "scripts":scripts,"resources":resources})
}

#[test]
fn checks_zip_limits_and_directory_count_before_reading_entries() {
    let mut output = ZipWriter::new(Cursor::new(Vec::new()));
    output
        .start_file("manifest.json", SimpleFileOptions::default())
        .unwrap();
    output.write_all(b"{}").unwrap();
    let bytes = output.finish().unwrap().into_inner();
    let zip = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let start = zip.central_directory_start() as usize;
    let mut expanded = bytes.clone();
    let advertised = (input::MAX_UPLOAD_EXPANDED as u32 + 1).to_le_bytes();
    expanded[start + 24..start + 28].copy_from_slice(&advertised);
    assert!(matches!(
        input::open(Cursor::new(expanded), Intake::Upload),
        Err(Error::Domain {
            code: "archive_upload_expansion",
            ..
        })
    ));
    let footer = bytes.len() - 22;
    assert_eq!(&bytes[footer..footer + 4], b"PK\x05\x06");
    let mut missing = bytes.clone();
    missing[footer + 8..footer + 12].fill(0);
    assert!(matches!(
        input::open(Cursor::new(missing), Intake::Upload),
        Err(Error::Domain {
            code: "invalid_zip",
            ..
        })
    ));
    let mut many = bytes;
    let oversized = (input::MAX_UPLOAD_ENTRIES as u16 + 1).to_le_bytes();
    many[footer + 8..footer + 10].copy_from_slice(&oversized);
    many[footer + 10..footer + 12].copy_from_slice(&oversized);
    assert!(matches!(
        input::open(Cursor::new(many), Intake::Upload),
        Err(Error::Domain {
            code: "archive_upload_expansion",
            ..
        })
    ));
}

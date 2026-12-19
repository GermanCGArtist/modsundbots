@group(0) @binding(0) var<uniform> camera: mat4x4<f32>;
@group(0) @binding(1) var atlas: texture_2d<f32>;
struct Output {
 @builtin(position) clip: vec4f,
 @location(0) uv: vec2f,
 @location(1) color: vec4f,
 @location(2) @interpolate(flat) tile: u32,
}
@vertex fn vs(@builtin(vertex_index) v:u32,@location(0) origin:vec3f,@location(1) side:u32,@location(2) tile:u32,@location(3) color:vec4f,@location(4) scale:vec3f)->Output{
 let corners=array<vec2f,6>(vec2f(0,0),vec2f(0,1),vec2f(1,1),vec2f(0,0),vec2f(1,1),vec2f(1,0));
 let uv=corners[v];
 let s=f32(side%2u);
 var p=vec3f(uv.x,s,uv.y);
 var shade=select(0.52,1.0,side==1u);
 if side>=4u {p=vec3f(s,1.-uv.y,uv.x);shade=0.68;}
 else if side>=2u {p=vec3f(uv.x,1.-uv.y,s);shade=0.84;}
 var o:Output;
 o.clip=camera*vec4f(origin+p*scale,1.);
 o.uv=uv;o.tile=tile;
 o.color=vec4f(pow(color.rgb,vec3f(2.2))*shade,color.a);
 return o;
}
@fragment fn fs(i:Output)->@location(0) vec4f {
 var c=i.color;
 if i.tile!=0u{
 let pos=vec2u(i.tile%128u,i.tile/128u)*16u+vec2u(clamp(i.uv*16.,vec2f(0.),vec2f(15.)));
 let t=textureLoad(atlas,vec2i(pos),0);
 if t.a<0.25 {discard;}
 c*=t;
 }
 return c;
}

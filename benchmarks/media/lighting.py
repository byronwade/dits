"""Small independent spatial and temporal lighting oracles.

FFmpeg generates the packed or planar source. NumPy evaluates trilinear
weights over the requested rectangle, with one rounding operation. Record
each file through both ordinary add and an explicit grade command.
"""
import numpy as np

from fixtures import Case, Group, ffmpeg, footage


LAYOUTS=("gray8","rgb24","rgba","gray16le","rgb48le","rgba64le",
         *(f"yuv{code}p{suffix}" for suffix in ("","10le","12le","16le") for code in (420,422,444)))


def build(layout,rgb):
    n,h,w,_=rgb.shape
    fmt="gray" if layout=="gray8" else layout
    base=ffmpeg("-f","rawvideo","-s",f"{w}x{h}","-pix_fmt","rgb24","-i","pipe:0","-c:v","rawvideo",
                "-threads",1,"-pix_fmt",fmt,"-f","rawvideo","pipe:1",data=rgb.tobytes())
    word=2 if layout.endswith("le") else 1
    bits=int(layout[-4:-2]) if layout.startswith("yuv") and word==2 else (16 if word==2 else 8)
    limit=(1<<bits)-1
    channels=4 if layout.startswith("rgba") else (3 if layout.startswith("rgb") else 1)
    size=len(base)//n
    assert size*n==len(base)
    scale=1<<(bits-8)
    variants=[]

    def variant(name,keys,box=None):
        x0,y0,width,height=box or (0,0,w,h)
        y,x=np.ogrid[:height,:width]
        dx,dy=width-1,height-1
        corners=[(dx-x)*(dy-y),x*(dy-y),(dx-x)*y,x*y]
        result=bytearray(base)
        frames=np.ndarray((n,h,w,channels),dtype="<u2" if word==2 else np.uint8,buffer=result,
                          strides=(size,w*channels*word,channels*word,word))
        assert frames.max()<=limit
        clipped=0
        for t in range(keys[0][0],keys[-1][0]+1):
            a,left=next((time,values) for time,values in keys[::-1] if time<=t)
            b,right=next((time,values) for time,values in keys if time>=t)
            dt=max(b-a,1)
            den=dx*dy*dt
            num=sum(weight*((dt-t+a)*l+(t-a)*r) for weight,l,r in zip(corners,left,right))
            offset=(2*num+den)//(2*den)
            view=frames[t,y0:y0+height,x0:x0+width,:3]
            shifted=view.astype(np.int64)+offset[:,:,None]
            clipped+=int(np.count_nonzero((shifted<0)|(shifted>limit)))
            view[:]=np.clip(shifted,0,limit)
        args=["--layout",layout,"--width",w,"--height",h]
        if box:
            args.extend(["--rect",":".join(map(str,box))])
        for t,values in keys:
            args.extend(["--key",f"{t}:"+",".join(map(str,values if len(set(values))>1 else values[:1]))])
        variants.append(Case(name,bytes(result),tuple(args),command="grade",
                             metrics={"clipped_samples":clipped,"keyframes":len(keys),"bits":bits}))

    variant("temporal-ramp",[(0,(-13*scale,)*4),(n//3,(17*scale,)*4),(n-1,(scale,)*4)])
    variant("moving-gradient",[(0,(-7*scale,4*scale,14*scale,2*scale)),
                              (n//2,(16*scale,-18*scale,0,21*scale)),(n-1,(scale,)*4)])
    variant("spot",[(1,(scale,4*scale,2*scale,8*scale)),(n-3,(11*scale,scale,2*scale,-8*scale))],
            (3,5,w*2//3,h//2))
    variant("final-frame",[(n-1,(-limit,limit,-1,1))],(w-29,h-21,29,21))
    return Group("video",f"light-{layout}",f"scene.{layout}",base,variants)


def lighting_catalog(profile,seed,gpus,select):
    if "video" in select:
        w,h,n=[(161,97,11),(320,180,16),(480,270,21)][seed%3]
        rgb=footage(seed,w,h,n)
        for fmt in LAYOUTS:
            yield "video",f"light-{fmt}",(w,h,n),lambda name=fmt:build(name,rgb)
